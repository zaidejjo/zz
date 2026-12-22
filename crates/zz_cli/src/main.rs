//! ZZ CLI entry point.
//!
//! Phase 1:
//! - `zz`            → interactive REPL
//! - `zz eval <src>` → evaluate source once and print the result
//! - `zz run <file>` → type-check and run a `.zz` file
//! - `zz check <file>` → parse and type-check a `.zz` file without running it
//! - `zz --help`     → usage

// nolock_selftest must NEVER be enabled in a release build. It disables the
// state lock for self-testing; shipping it would break shared-state safety.
#[cfg(all(feature = "nolock_selftest", not(debug_assertions)))]
compile_error!("nolock_selftest must never be enabled in release builds (debug_assertions off)");

use std::collections::HashMap;
use std::process::ExitCode;

mod bench_runner;
mod build_progress;
mod commands;
mod cover;
mod daemon;
mod doctor;
mod pm;
mod setup;
mod toolchain;
mod ui;
mod upgrade;
mod vm_disasm;
mod watch;

// Re-export helpers extracted into `commands/helpers` during Phase D so that
// inline command logic still calls them unqualified and external modules
// (`cover`, `pm`, `watch`) keep resolving them at crate level.
pub(crate) use crate::commands::helpers::{
    extract_feature_flags, parse_flag_value, parse_path_and_flags, print_subcommand_help,
    resolve_run_entry, split_train_args, wants_help, USAGE,
};

use zz_frontend::diag::{error_code_lookup, ErrorCode, ALL_ERROR_CODES};

use zz_session::Session;
use zz_test_runner::{enforce_project_zz, load_vm_plugins};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Stack reserved for the thread that runs the CLI.
///
/// The OS default for a process' main thread is 1 MiB on Windows (8 MiB on
/// macOS/Linux). Parsing, checking, IR lowering and the interpreter all
/// recurse once per nested construct, and a *debug* binary's frames are an
/// order of magnitude larger than a release build's: 20 levels of nested
/// parentheses overflow the 1 MiB Windows default with
/// `STATUS_STACK_OVERFLOW` (exit -1073741571), while a release binary needs
/// under 128 KiB. Compilers reserve a worker stack for the same reason;
/// 16 MiB keeps deep (not adversarial) programs working everywhere.
const CLI_STACK_BYTES: usize = 16 * 1024 * 1024;

fn main() -> ExitCode {
    // Run everything on a worker thread with a known stack size instead of
    // the platform default (see CLI_STACK_BYTES).
    let worker = std::thread::Builder::new()
        .name("zz".to_string())
        .stack_size(CLI_STACK_BYTES)
        .spawn(main_inner);
    match worker {
        Ok(handle) => match handle.join() {
            Ok(code) => code,
            // The panic itself is already rendered by the panic hook; only
            // the exit status is ours to choose.
            Err(_) => ExitCode::FAILURE,
        },
        Err(e) => {
            eprintln!("zz: cannot start worker thread: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main_inner() -> ExitCode {
    // Self-heal ~/.zz/bin + PATH hint on every run (cheap, silent when piped).
    // No hint when already running setup/completion — that *is* the fix.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let early_cmd = args.first().map(String::as_str);
    let self_managing = matches!(early_cmd, Some("setup") | Some("completion"));
    setup::auto_heal(self_managing);

    // Separate the subcommand from flags and path.
    let cmd = args.first().map(String::as_str);
    let rest = args.get(1..).unwrap_or(&[]);

    match cmd {
        None => match zz_repl::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("zz: repl error: {e}");
                ExitCode::FAILURE
            }
        },
        Some("eval") => {
            let src = rest.join(" ");
            let mut session = Session::new("<eval>");
            let output = session.eval_to_console(&src);
            if !output.is_empty() {
                println!("{output}");
            }
            if session.last_eval_had_errors() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            }
        }
        Some("run") => commands::run::run_cmd(rest),
        Some("dis") => {
            let summary = rest.iter().any(|a| a == "--stats");
            let vm = summary || rest.iter().any(|a| a == "--vm");
            let file = rest.iter().find(|a| !a.starts_with('-'));
            match dis_file(file, vm, summary) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => {
                    eprintln!("zz: {msg}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("explain") => {
            if rest.is_empty() {
                return explain_list_command();
            }
            explain_command(rest)
        }
        Some("build") => match build_cmd(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("profile") => match profile_cmd(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("daemon") => match daemon::daemon_cmd(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },

        Some("check") => commands::check_fix::check_cmd(rest),
        Some("fix") => commands::check_fix::fix_cmd(rest),
        Some("fmt") => {
            // `--help` prints usage and exits without reformatting the
            // tree (#586) — `fmt` rewrites files in place.
            if wants_help(rest) {
                print_subcommand_help("fmt");
                return ExitCode::SUCCESS;
            }
            // Extract --format <value> and --range start:end before
            // path/flag parsing so the values aren't mistaken for paths.
            let mut format_value: Option<String> = None;
            let mut range_value: Option<String> = None;
            let mut diff_mode = false;
            let mut rest_filtered = Vec::with_capacity(rest.len());
            let mut rest_iter = rest.iter().peekable();
            while let Some(a) = rest_iter.next() {
                if a == "--format" {
                    format_value = rest_iter.next().cloned();
                    continue;
                }
                if let Some(v) = a.strip_prefix("--format=") {
                    format_value = Some(v.to_string());
                    continue;
                }
                if a == "--range" {
                    range_value = rest_iter.next().cloned();
                    continue;
                }
                if let Some(v) = a.strip_prefix("--range=") {
                    range_value = Some(v.to_string());
                    continue;
                }
                if a == "--diff" {
                    diff_mode = true;
                    continue;
                }
                rest_filtered.push(a.clone());
            }
            // --explain-inference: dump inference vars/obligations after checking.
            if rest_filtered.iter().any(|a| a == "--explain-inference") {
                std::env::set_var("ZZ_EXPLAIN_INFERENCE", "1");
                rest_filtered.retain(|a| a != "--explain-inference");
            }
            let (path, flags) = parse_path_and_flags(&rest_filtered);
            let check_only =
                flags.contains(&"--check".to_string()) || flags.contains(&"-c".to_string());
            let stdin = flags.contains(&"--stdin".to_string());
            // --config <path> overrides config file discovery; defaults to
            // discovering zzfmt.toml / zz.toml [fmt] from the target path.
            let config_path: Option<&str> = flags
                .iter()
                .find_map(|f| f.strip_prefix("--config="))
                .or_else(|| {
                    let idx = flags.iter().position(|f| f == "--config");
                    idx.and_then(|i| flags.get(i + 1).map(|s| s.as_str()))
                });
            let start_path = config_path.or(path.as_deref()).unwrap_or(".");
            let config = zz_fmt::config::load_config(std::path::Path::new(start_path));
            // --format json for machine-readable --check output.
            let format_json = matches!(format_value.as_deref(), Some("json"));
            if format_value.is_some() && !format_json {
                eprintln!(
                    "zz: unknown `--format` value `{}` (expected `json`)\n\
                     hint: run `zz fmt --format json <path>`",
                    format_value.as_deref().unwrap_or_default()
                );
                return ExitCode::FAILURE;
            }
            // --diff prints unified diffs to stdout and exits 0.
            let format_diff = diff_mode;
            if format_diff && (check_only || stdin || format_json) {
                eprintln!(
                    "zz: `--diff` cannot be combined with --check, --stdin, or --format json"
                );
                return ExitCode::FAILURE;
            }
            // --range start:end formats only lines start..=end (1-indexed).
            let mut range: Option<(usize, usize)> = None;
            if let Some(r) = &range_value {
                let parts: Vec<&str> = r.split(':').collect();
                if parts.len() == 2 {
                    if let (Ok(s), Ok(e)) = (parts[0].parse::<usize>(), parts[1].parse::<usize>()) {
                        range = Some((s, e));
                    }
                }
                if range.is_none() {
                    eprintln!(
                        "zz: invalid `--range` value `{r}` (expected `start:end`, e.g. `--range=5:10`)"
                    );
                    return ExitCode::FAILURE;
                }
            }
            match fmt_command(
                path,
                check_only,
                stdin,
                &config,
                format_json,
                range,
                format_diff,
            ) {
                Ok(changed) => {
                    if check_only && changed {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(msg) => {
                    eprintln!("zz: {msg}");
                    ExitCode::FAILURE
                }
            }
        }
        Some("test") => match zz_test_runner::test_command(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("bench") => match bench_runner::bench_command(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("cover") => match cover::cover_command(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        // Package manager commands
        Some("init") => match pm::init(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("new") => match pm::new(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("add") => match pm::add(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("install") | Some("i") => match pm::install(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("remove") | Some("uninstall") => match pm::remove(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("update") => match pm::update(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("outdated") => match pm::outdated(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("deps") => match pm::deps(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("audit") => match pm::audit(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("generate-wrapper") => match pm::generate_wrapper(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("plugin") => match pm::plugin(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("clean") => match pm::clean(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("search") => match pm::search(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("info") => match pm::info(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("registry") => match pm::registry(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("login") => match pm::login(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("publish") => match pm::publish(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("cache") => match pm::cache(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("setup") => match setup::run(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("upgrade") => match upgrade::run(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("doctor") => match doctor::run(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("toolchain") => match toolchain::run(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("completion") => match setup::print_completion(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("--help") | Some("-h") => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("--version") | Some("-V") => {
            println!("zz {VERSION}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("zz: unknown command `{other}`\n");
            eprint!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Print the explanation of an error code for `zz explain <code>`.
fn explain_command(args: &[String]) -> ExitCode {
    let code_str = args.first().map(|s| s.as_str()).unwrap_or("");
    let code = if let Some(s) = code_str.strip_prefix('Z') {
        match s.parse::<u32>() {
            Ok(n) => ErrorCode(n),
            Err(_) => {
                eprintln!("zz explain: invalid code `{code_str}` (expected format like Z0001)");
                eprintln!("Run `zz explain` without arguments to list all codes.");
                return ExitCode::FAILURE;
            }
        }
    } else {
        eprintln!("zz explain: invalid code `{code_str}` (expected format like Z0001)");
        eprintln!("Run `zz explain` without arguments to list all codes.");
        return ExitCode::FAILURE;
    };

    match error_code_lookup(code) {
        Some(entry) => {
            println!("{} — {}", code, entry.title);
            println!();
            println!("{}", entry.description);
            println!();
            println!("Bad:");
            for line in entry.bad_example.lines() {
                println!("  {line}");
            }
            println!();
            println!("Fixed:");
            for line in entry.fixed_example.lines() {
                println!("  {line}");
            }
            ExitCode::SUCCESS
        }
        None => {
            eprintln!("zz explain: unknown code `{code_str}`");
            eprintln!("Run `zz explain` without arguments to list all codes.");
            ExitCode::FAILURE
        }
    }
}

/// List all error codes for `zz explain` (no arguments).
fn explain_list_command() -> ExitCode {
    println!("ZZ error codes:");
    println!();
    for entry in ALL_ERROR_CODES {
        println!("  {} — {}", entry.code, entry.title);
    }
    println!();
    println!("Run `zz explain <CODE>` for details, e.g. `zz explain Z0001`.");
    ExitCode::SUCCESS
}

/// A `.zz` program ready to execute: loaded modules, HIR types, and a
/// fully seeded interpreter (natives, consts, pure-ZZ stdlib, aliases).
/// `zz dis <file>`: disassemble `.zzc` bytes (or a `.zz` program lowered
/// in memory) to stable text.
fn dis_file(path: Option<&String>, vm: bool, summary: bool) -> Result<(), String> {
    let usage = if vm {
        "zz dis --vm [--stats] [<file.zzc|file.zz>]"
    } else {
        "zz dis [<file.zzc|file.zz>]"
    };
    let show_ops = !summary;
    let path = resolve_run_entry(
        path,
        usage,
        "provide a .zzc file or a .zz file to disassemble",
    )?;
    if path.ends_with(".zzc") {
        let bytes = std::fs::read(&path).map_err(|e| format!("zz: cannot read {path}: {e}"))?;
        let module = zz_ir::codec::decode(&bytes).map_err(|e| format!("zz: invalid .zzc: {e}"))?;
        if vm {
            // Raised chunks carry no source map; ops print without sites.
            let chunk = zz_ir::raise::raise(&module)
                .map_err(|e| format!("zz: bytecode raise failed: {e}"))?;
            print!("{}", vm_disasm::render_module(&path, "", &chunk, show_ops));
            return Ok(());
        }
        print!("{}", zz_ir::dis::disassemble(&module));
        return Ok(());
    }
    let prep = crate::commands::run::prepare_run(&path, &[], None)?;
    for (i, program) in prep.programs.iter().enumerate() {
        let native_names: std::sync::Arc<std::collections::HashSet<String>> =
            std::sync::Arc::new(prep.interp.natives.keys().cloned().collect());
        let chunk = zz_runtime::vm::Compiler::compile_program_typed_with_resolutions(
            program,
            prep.types.clone(),
            HashMap::new(),
            prep.structs.clone(),
            prep.enums.clone(),
            native_names,
            prep.resolutions.clone(),
        );
        let name = prep
            .files
            .get(i)
            .map(|(n, _)| n.clone())
            .unwrap_or_default();
        if vm {
            let source = prep
                .files
                .get(i)
                .map(|(_, s)| s.as_str())
                .unwrap_or_default();
            print!(
                "{}",
                vm_disasm::render_module(&name, source, &chunk, show_ops)
            );
            continue;
        }
        let module = zz_ir::lower::lower_typed(&chunk, &prep.funcs)
            .map_err(|e| format!("zz: ir lower failed: {e}"))?;
        println!("; module {name}");
        print!("{}", zz_ir::dis::disassemble(&module));
    }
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
        .map(std::path::PathBuf::from)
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
    let native_names: std::sync::Arc<std::collections::HashSet<String>> =
        std::sync::Arc::new(prep.interp.natives.keys().cloned().collect());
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
    std::fs::write(&output, &bytes)
        .map_err(|e| format!("zz: cannot write {}: {e}", output.display()))?;
    eprintln!(
        "zz: wrote {} ({} bytes, {} funcs)",
        output.display(),
        bytes.len(),
        module.funcs.len()
    );
    Ok(())
}

/// `zz build [FLAGS] [<file>]`: always a native Clang binary.
///
/// Default (`zz build`): static self-contained binary (ThinLTO, DCE,
/// stripped). Falls back to dynamic with a note where static is
/// impossible (macOS targets, missing static system libraries);
/// explicit `--static` errors there instead. The Rust native runtime
/// links statically too (rlib, no RUNPATH — #303), so FFI programs
/// stay static.
/// `-p/--release/-O3` selects the dynamic optimized build; `--dynamic`
/// selects the fast dynamic debug build (`-O0 -g`).
/// Output (authoritative, no legacy duplicates): standalone builds place
/// `./<stem>` in the current working directory; project builds (file
/// omitted inside a project, or any source under a project) publish to
/// `<project-root>/bin/` named after `[package] name` (entry) or the
/// file stem (non-entry files). Bare `-o` renames inside that directory;
/// path-like `-o` is used as-is relative to the current directory.
/// (`zz run` without `--native` is the only command that executes
/// through the VM, leaving no build artifacts.)
fn build_cmd(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "usage: zz build [-p|--release|-O3|--static|--dynamic|--full|--pgo|--optimize-max] [--target <triple>] [--cc <clang|zig>] [--embed <dir>] [--features <list>|--all-features] [-o <name>] [<file.zz>]\n\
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
    let allow_source_builds = flag_args.iter().any(|a| a == "--allow-source-builds");
    let allow_hooks = flag_args.iter().any(|a| a == "--allow-hooks");
    let target = parse_flag_value(&flag_args, "--target");
    let cc = parse_flag_value(&flag_args, "--cc");
    let embed = parse_flag_value(&flag_args, "--embed").map(std::path::PathBuf::from);
    let output = parse_flag_value(&flag_args, "--output")
        .or_else(|| parse_flag_value(&flag_args, "-o"))
        .map(std::path::PathBuf::from);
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
        None => resolve_run_entry(
            None,
            "zz build [-p|--release|-O3|--static|--dynamic|--full|--pgo] [--target <triple>] [--cc <clang|zig>] [--embed <dir>] [-o <name>] [<file.zz>]",
            "provide the path to a .zz file to build (or run inside a project)",
        )?,
    };
    let path = path.as_str();
    let p = std::path::Path::new(path);

    // Fail fast on an unsatisfied `[package] zz` compiler requirement.
    crate::enforce_project_zz(p)?;
    zz_loader::validate_feature_selection(p, &features)?;

    // Default (no flags) is a static self-contained build; `--full`
    // selects max optimization (full LTO; plus PGO when training args
    // follow `--`); -p is the dynamic optimized build, --dynamic the
    // fast dynamic debug build. --static/--pgo select their own option
    // sets. Guards (PGO-cross, explicit-static-macOS) in validate()
    // apply uniformly; default-static downgrade paths (macOS, missing
    // static syslibs) fall back to dynamic with a note instead.
    let mode = if is_pgo {
        zz_build::BuildMode::Pgo
    } else if is_static {
        zz_build::BuildMode::Static
    } else if is_full {
        zz_build::BuildMode::Full
    } else if is_optimize_max {
        zz_build::BuildMode::OptimizeMax
    } else if release {
        zz_build::BuildMode::Release
    } else if is_dynamic {
        zz_build::BuildMode::Dev
    } else {
        zz_build::BuildMode::Static
    };
    let allow_downgrade = mode == zz_build::BuildMode::Static && !is_static;
    let mut provider = match cc.as_deref() {
        None => zz_codegen::ClangProvider::Any,
        Some(name) => zz_codegen::ClangProvider::parse(name).ok_or_else(|| {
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
        zz_codegen::ClangProvider::Zig if is_pgo_mode => {
            return Err(
                "PGO instrumentation requires system clang; zig cc does not emit profile counters\n\
                 hint: drop `--cc zig` (or use `--cc clang`) so `zz build --pgo` / `--full --` / \
                 `--optimize-max` can instrument the binary"
                    .to_string(),
            );
        }
        zz_codegen::ClangProvider::Any if is_pgo_mode => {
            provider = zz_codegen::ClangProvider::Clang;
        }
        _ => {}
    }
    let rel = zz_build::ReleaseOptions {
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
    };
    let mode_str = match mode {
        zz_build::BuildMode::Dev => "dev",
        zz_build::BuildMode::Release => "release",
        zz_build::BuildMode::Static => "static",
        zz_build::BuildMode::Pgo | zz_build::BuildMode::PgoUse => "pgo",
        zz_build::BuildMode::Full | zz_build::BuildMode::FullPgo => "full",
        zz_build::BuildMode::OptimizeMax => "optimize-max",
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
        let dest = crate::daemon::daemon_build(p)?;
        crate::ui::ok(&format!("built {} (daemon)", dest.display()));
        println!("built {}", dest.display());
        return Ok(());
    }
    let rel = zz_build::ReleaseOptions {
        observer: zz_build::ObserverSlot::new(progress.clone()),
        ..rel
    };
    // `build_release` probes the build cache first and short-circuits on a
    // hit (no frontend, no `[1/5]`), and otherwise runs the full pipeline
    // through `rel.observer` (`progress`) so all five steps render.
    let dest = zz_build::build_release(p, mode, &rel).map_err(|e| e.to_string())?;
    let meta = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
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
    if std::process::Command::new("llvm-profdata")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        return Err("llvm-profdata not found\n\
            hint: install LLVM tools (apt: llvm, brew: llvm) to use `--full -- <args>`"
            .to_string());
    }
    let p = std::path::Path::new(path);
    crate::enforce_project_zz(p)?;

    // Same header rule as plain `zz build`: the package name, not the path.
    let target = zz_build::build_target(p);
    crate::ui::header(&format!("building {} (full+profile)", target.label()));
    // Both legs render their five steps indented under the outer
    // `[i/4]` pipeline (#629).
    let progress = std::sync::Arc::new(crate::build_progress::BuildProgress::new(
        crate::build_progress::Style::Nested,
    ));
    let pgo_rel = zz_build::ReleaseOptions {
        observer: zz_build::ObserverSlot::new(progress.clone()),
        ..rel.clone()
    };
    crate::ui::step(1, 4, "Instrumented build");
    let instrumented = zz_build::build_release(p, zz_build::BuildMode::Pgo, &pgo_rel)?;
    crate::ui::ok("instrumented build done");

    crate::ui::step(2, 4, "Training run");
    let prof_dir = std::env::temp_dir().join(format!("zz-full-profile-{}", std::process::id()));
    if prof_dir.exists() {
        let _ = std::fs::remove_dir_all(&prof_dir);
    }
    std::fs::create_dir_all(&prof_dir).map_err(|e| format!("cannot create profile dir: {e}"))?;
    let profraw = prof_dir.join("zz.profraw");
    let status = std::process::Command::new(&instrumented)
        .args(train_args)
        .env("LLVM_PROFILE_FILE", &profraw)
        .status()
        .map_err(|e| format!("cannot run training binary: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&prof_dir);
        return Err(format!(
            "training run failed (exit {})\n\
              hint: the workload must succeed for profile data to be valid",
            status.code().unwrap_or(-1)
        ));
    }

    crate::ui::step(3, 4, "Merging profile");
    let mut raw_files: Vec<std::path::PathBuf> = std::fs::read_dir(&prof_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("profraw"))
                .collect()
        })
        .unwrap_or_default();
    raw_files.sort();
    if raw_files.is_empty() {
        let _ = std::fs::remove_dir_all(&prof_dir);
        return Err("no profile data collected\n\
            hint: the training run must execute instrumented code (check its args)"
            .to_string());
    }
    let cwd = std::env::current_dir().map_err(|e| format!("cannot get cwd: {e}"))?;
    let profdata = cwd.join("default.profdata");
    let merge = std::process::Command::new("llvm-profdata")
        .arg("merge")
        .arg("-o")
        .arg(&profdata)
        .args(&raw_files)
        .output()
        .map_err(|e| format!("cannot run llvm-profdata: {e}"))?;
    let _ = std::fs::remove_dir_all(&prof_dir);
    if !merge.status.success() {
        return Err(format!(
            "llvm-profdata merge failed: {}\n\
              hint: inspect {} and retry",
            String::from_utf8_lossy(&merge.stderr).trim(),
            profdata.display()
        ));
    }

    crate::ui::step(4, 4, "Optimized build (full LTO + PGO)");
    let dest = match zz_build::build_release(p, zz_build::BuildMode::FullPgo, &pgo_rel) {
        Ok(dest) => {
            let meta = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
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
    let _ = std::fs::remove_file(&profdata);
    println!("built {}", dest.display());
    Ok(())
}

/// `zz build --optimize-max <file.zz>`: maximum optimization — instrument,
/// train (no args), merge, rebuild optimized with full LTO + PGO use +
/// native CPU + relaxed float.
fn build_optimize_max(path: &str, rel: &zz_build::ReleaseOptions) -> Result<(), String> {
    // Fail fast: merging needs llvm-profdata.
    if std::process::Command::new("llvm-profdata")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        return Err("llvm-profdata not found\n\
            hint: install LLVM tools (apt: llvm, brew: llvm) to use `--optimize-max`"
            .to_string());
    }
    let p = std::path::Path::new(path);
    crate::enforce_project_zz(p)?;
    let target = zz_build::build_target(p);
    crate::ui::header(&format!("building {} (optimize-max)", target.label()));
    let progress = std::sync::Arc::new(crate::build_progress::BuildProgress::new(
        crate::build_progress::Style::Nested,
    ));
    let pgo_rel = zz_build::ReleaseOptions {
        observer: zz_build::ObserverSlot::new(progress.clone()),
        ..rel.clone()
    };
    crate::ui::step(1, 4, "Instrumented build");
    let instrumented = zz_build::build_release(p, zz_build::BuildMode::Pgo, &pgo_rel)?;
    crate::ui::ok("instrumented build done");

    crate::ui::step(2, 4, "Training run");
    let prof_dir = std::env::temp_dir().join(format!("zz-om-profile-{}", std::process::id()));
    if prof_dir.exists() {
        let _ = std::fs::remove_dir_all(&prof_dir);
    }
    std::fs::create_dir_all(&prof_dir).map_err(|e| format!("cannot create profile dir: {e}"))?;
    let profraw = prof_dir.join("zz.profraw");
    let status = std::process::Command::new(&instrumented)
        .env("LLVM_PROFILE_FILE", &profraw)
        .status()
        .map_err(|e| format!("cannot run training binary: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&prof_dir);
        return Err(format!(
            "training run failed (exit {})\n\
              hint: the workload must succeed for profile data to be valid",
            status.code().unwrap_or(-1)
        ));
    }

    crate::ui::step(3, 4, "Merging profile");
    let mut raw_files: Vec<std::path::PathBuf> = std::fs::read_dir(&prof_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("profraw"))
                .collect()
        })
        .unwrap_or_default();
    raw_files.sort();
    if raw_files.is_empty() {
        let _ = std::fs::remove_dir_all(&prof_dir);
        return Err("no profile data collected\n\
            hint: the training run must execute instrumented code"
            .to_string());
    }
    let cwd = std::env::current_dir().map_err(|e| format!("cannot get cwd: {e}"))?;
    let profdata = cwd.join("default.profdata");
    let merge = std::process::Command::new("llvm-profdata")
        .arg("merge")
        .arg("-o")
        .arg(&profdata)
        .args(&raw_files)
        .output()
        .map_err(|e| format!("cannot run llvm-profdata: {e}"))?;
    let _ = std::fs::remove_dir_all(&prof_dir);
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
    std::env::set_var("ZZ_PGO_PROFILE", &profdata);
    let dest = match zz_build::build_release(p, zz_build::BuildMode::OptimizeMax, &pgo_rel) {
        Ok(dest) => {
            let meta = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            progress.after_cache_hit(&dest, meta);
            crate::ui::ok(&format!(
                "built {} (optimize-max, {})",
                dest.display(),
                crate::ui::human_bytes(meta)
            ));
            dest
        }
        Err(e) => {
            std::env::remove_var("ZZ_PGO_PROFILE");
            return Err(format!(
                "{e}\nhint: {} left in place — fix and re-run to retry phase 2",
                profdata.display()
            ));
        }
    };
    std::env::remove_var("ZZ_PGO_PROFILE");
    let _ = std::fs::remove_file(&profdata);
    println!("built {}", dest.display());
    Ok(())
}

/// `zz profile [<file.zz>] [-- args]`: PGO end to end.
///
/// Phase 1 instruments (`-fprofile-generate`), the training run executes
/// with the given args, `llvm-profdata` merges coverage, and phase 2
/// rebuilds optimized (`-fprofile-use`). Profile files are cleaned up on
/// success; on failure they are left in place with a hint.
fn profile_cmd(args: &[String]) -> Result<(), String> {
    let (left, train_args) = split_train_args(args);
    let path: String = match left.iter().find(|a| !a.starts_with('-')).cloned() {
        Some(p) => p,
        None => resolve_run_entry(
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
    if std::process::Command::new("llvm-profdata")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        return Err("llvm-profdata not found\n\
            hint: install LLVM tools (apt: llvm, brew: llvm) to use `zz profile`"
            .to_string());
    }
    let p = std::path::Path::new(path.as_str());
    let rel = zz_build::ReleaseOptions::default();

    crate::ui::header(&format!("profiling {path}"));
    // Nested steps: the outer `[i/4]` pipeline owns the numbering (#629).
    let progress = std::sync::Arc::new(crate::build_progress::BuildProgress::new(
        crate::build_progress::Style::Nested,
    ));
    let pgo_rel = zz_build::ReleaseOptions {
        observer: zz_build::ObserverSlot::new(progress.clone()),
        ..rel.clone()
    };
    crate::ui::step(1, 4, "Instrumented build");
    let instrumented = zz_build::build_release(p, zz_build::BuildMode::Pgo, &pgo_rel)?;
    crate::ui::ok("instrumented build done");

    crate::ui::step(2, 4, "Training run");
    let prof_dir = std::env::temp_dir().join(format!("zz-profile-{}", std::process::id()));
    if prof_dir.exists() {
        let _ = std::fs::remove_dir_all(&prof_dir);
    }
    std::fs::create_dir_all(&prof_dir).map_err(|e| format!("cannot create profile dir: {e}"))?;
    let profraw = prof_dir.join("zz.profraw");
    let status = std::process::Command::new(&instrumented)
        .args(&train_args)
        .env("LLVM_PROFILE_FILE", &profraw)
        .status()
        .map_err(|e| format!("cannot run training binary: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&prof_dir);
        return Err(format!(
            "training run failed (exit {})\n\
              hint: the workload must succeed for profile data to be valid",
            status.code().unwrap_or(-1)
        ));
    }

    crate::ui::step(3, 4, "Merging profile");
    let mut raw_files: Vec<std::path::PathBuf> = std::fs::read_dir(&prof_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("profraw"))
                .collect()
        })
        .unwrap_or_default();
    raw_files.sort();
    if raw_files.is_empty() {
        let _ = std::fs::remove_dir_all(&prof_dir);
        return Err("no profile data collected\n\
            hint: the training run must execute instrumented code (check its args)"
            .to_string());
    }
    let cwd = std::env::current_dir().map_err(|e| format!("cannot get cwd: {e}"))?;
    let profdata = cwd.join("default.profdata");
    let merge = std::process::Command::new("llvm-profdata")
        .arg("merge")
        .arg("-o")
        .arg(&profdata)
        .args(&raw_files)
        .output()
        .map_err(|e| format!("cannot run llvm-profdata: {e}"))?;
    let _ = std::fs::remove_dir_all(&prof_dir);
    if !merge.status.success() {
        return Err(format!(
            "llvm-profdata merge failed: {}\n\
              hint: inspect {} and retry",
            String::from_utf8_lossy(&merge.stderr).trim(),
            profdata.display()
        ));
    }

    crate::ui::step(4, 4, "Optimized build");
    let dest = match zz_build::build_release(p, zz_build::BuildMode::PgoUse, &pgo_rel) {
        Ok(dest) => {
            let meta = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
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
    let _ = std::fs::remove_file(&profdata);
    println!("built {}", dest.display());
    Ok(())
}

/// Result of checking one file with `zz fmt --check --format json`.
#[derive(serde::Serialize)]
struct FmtCheckResult {
    path: String,
    needs_format: bool,
    error: Option<String>,
    diff: Option<String>,
}

/// Top-level entry for `zz fmt`.
///
/// Modes:
/// - `stdin=true`: read source from stdin, write formatted output to
///   stdout. Honors `--check` by exiting 1 if stdin needs formatting
///   without producing output.
/// - `stdin=false`: format every `.zz` file under `path_arg` (or
///   `.` if not given) in place, or print a unified diff for files
///   that need formatting under `--check`.
///
/// Uses `zz_fmt::discover` for gitignore-aware file discovery and
/// `zz_fmt::format_sources_parallel` for concurrent formatting via rayon.
///
/// `config` comes from `zzfmt.toml` / `zz.toml [fmt]` discovery, or
/// `FmtConfig::default()` when no config file is found.
/// When `format_json` and `check_only` are both true, results are
/// emitted as a JSON array on stdout instead of human-readable text.
///
/// Returns `Ok(true)` when at least one file (or stdin) needed
/// formatting — the caller uses this to choose the exit code.
fn fmt_command(
    path_arg: Option<String>,
    check_only: bool,
    stdin: bool,
    config: &zz_fmt::FmtConfig,
    format_json: bool,
    range: Option<(usize, usize)>,
    format_diff: bool,
) -> Result<bool, String> {
    use std::io::Read;

    if stdin {
        let mut source = String::new();
        std::io::stdin()
            .read_to_string(&mut source)
            .map_err(|e| format!("cannot read stdin: {e}"))?;
        let source = match range {
            Some((start, end)) => zz_fmt::pipeline::format_range(&source, start, end, config)
                .map_err(|e| format!("{e}"))?,
            None => source,
        };
        // O(1) warm path: identical stdin seen clean before.
        if zz_fmt::cache::is_clean(&source, config) {
            if !check_only {
                print!("{source}");
            }
            if format_json {
                let result = FmtCheckResult {
                    path: "<stdin>".to_string(),
                    needs_format: false,
                    error: None,
                    diff: None,
                };
                println!("{}", serde_json::to_string(&result).unwrap());
                return Ok(false);
            }
            return Ok(false);
        }
        return match zz_fmt::format_source(&source, config) {
            Ok(formatted) => {
                if formatted != source {
                    if format_diff {
                        // --diff: print diff to stdout, exit 0 regardless.
                        let diff = zz_fmt::diff::unified_diff("<stdin>", &source, &formatted)
                            .unwrap_or_default();
                        println!("{diff}");
                        return Ok(false);
                    }
                    if check_only {
                        if format_json {
                            let diff = zz_fmt::diff::unified_diff("<stdin>", &source, &formatted)
                                .unwrap_or_default();
                            let result = FmtCheckResult {
                                path: "<stdin>".to_string(),
                                needs_format: true,
                                error: None,
                                diff: Some(diff),
                            };
                            println!("{}", serde_json::to_string(&result).unwrap());
                            return Ok(true);
                        }
                        // Emit a colored unified diff so callers can see what
                        // would change (red removals, green additions).
                        let diff = zz_fmt::diff::unified_diff("<stdin>", &source, &formatted)
                            .unwrap_or_default();
                        eprint!("{diff}");
                    } else {
                        print!("{formatted}");
                    }
                    Ok(true)
                } else {
                    // Check mode is strictly read-only: never record a clean
                    // marker in the cache while --check is active.
                    if !check_only {
                        zz_fmt::cache::mark_clean(&source, config);
                    }
                    if !check_only {
                        print!("{formatted}");
                    }
                    Ok(false)
                }
            }
            Err(e) => {
                if format_diff {
                    // --diff: report format error to stderr, exit 1.
                    eprintln!("format error: {e}");
                    return Ok(true);
                }
                if format_json && check_only {
                    let result = FmtCheckResult {
                        path: "<stdin>".to_string(),
                        needs_format: false,
                        error: Some(format!("{e}")),
                        diff: None,
                    };
                    println!("{}", serde_json::to_string(&result).unwrap());
                    return Ok(true);
                }
                Err(format!("format error: {e}"))
            }
        };
    }

    // Discover .zz files using gitignore-aware walker.
    let raw = path_arg.as_deref().unwrap_or(".");
    let base = std::path::PathBuf::from(raw);
    let files = zz_fmt::discover(&[base]).map_err(|e| format!("file discovery failed: {e}"))?;

    if files.is_empty() {
        return Err(format!("no .zz files found in `{raw}`"));
    }

    // Read all files into memory, then format in parallel (pure, no disk I/O).
    // This avoids writing files when --check is active.
    let sources: Vec<(std::path::PathBuf, String)> = files
        .iter()
        .filter_map(|p| {
            std::fs::read_to_string(p)
                .ok()
                .map(|s| (p.clone(), s))
                .filter(|(_, s)| !s.is_empty())
        })
        .collect();

    let mut results: Vec<Result<String, zz_fmt::FmtError>> = Vec::with_capacity(sources.len());

    if let Some((start, end)) = range {
        // Range formatting: process each file sequentially with format_range.
        for (path, src) in &sources {
            let r = zz_fmt::pipeline::format_range(src, start, end, config)
                .map_err(|e| zz_fmt::FmtError::io(path, std::io::Error::other(e.to_string())));
            results.push(r);
        }
    } else {
        // Parallel whole-file formatting (existing path).
        let src_refs: Vec<(&std::path::PathBuf, &str)> =
            sources.iter().map(|(p, s)| (p, s.as_str())).collect();
        // O(1) warm path: files proven clean on a previous run skip the pipeline.
        let todo_idx: Vec<usize> = src_refs
            .iter()
            .enumerate()
            .filter(|(_, (_, s))| !zz_fmt::cache::is_clean(s, config))
            .map(|(i, _)| i)
            .collect();
        let todo_refs: Vec<(&std::path::PathBuf, &str)> =
            todo_idx.iter().map(|&i| src_refs[i]).collect();
        let todo_results = zz_fmt::format_sources_parallel(&todo_refs, config);
        {
            let mut todo_iter = todo_results.into_iter();
            let mut todo_pos = 0;
            for (i, (_, src)) in src_refs.iter().enumerate() {
                if todo_idx.get(todo_pos) == Some(&i) {
                    todo_pos += 1;
                    let r = todo_iter.next().expect("parallel results align");
                    if let Ok(formatted) = &r {
                        if formatted == *src && !check_only {
                            // Check mode is strictly read-only: never record a clean
                            // marker in the cache while --check is active.
                            zz_fmt::cache::mark_clean(src, config);
                        }
                    }
                    results.push(r);
                } else {
                    results.push(Ok((*src).to_string()));
                }
            }
        }
    }

    let mut needs_format = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut check_results: Vec<FmtCheckResult> = Vec::new();

    for (i, result) in results.into_iter().enumerate() {
        let formatted = match result {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("error: {e}"));
                if format_json && check_only {
                    let (path, _) = &sources[i];
                    check_results.push(FmtCheckResult {
                        path: path.display().to_string(),
                        needs_format: false,
                        error: Some(format!("{e}")),
                        diff: None,
                    });
                }
                continue;
            }
        };

        let (path, original) = &sources[i];
        let path_str = path.display().to_string();

        if formatted == *original {
            continue;
        }
        needs_format += 1;

        if format_diff {
            // --diff: print unified diff to stdout, don't write.
            let diff =
                zz_fmt::diff::unified_diff(&path_str, original, &formatted).unwrap_or_default();
            println!("{diff}");
        } else if check_only {
            if format_json {
                let diff =
                    zz_fmt::diff::unified_diff(&path_str, original, &formatted).unwrap_or_default();
                check_results.push(FmtCheckResult {
                    path: path_str.clone(),
                    needs_format: true,
                    error: None,
                    diff: Some(diff),
                });
            } else {
                eprintln!("\x1b[33mwarning:\x1b[0m {path_str} needs formatting");
                // Colored unified diff: red removals, green additions.
                let diff =
                    zz_fmt::diff::unified_diff(&path_str, original, &formatted).unwrap_or_default();
                eprint!("{diff}");
            }
        } else {
            if let Err(e) = std::fs::write(path, &formatted) {
                errors.push(format!("cannot write `{path_str}`: {e}"));
                continue;
            }
            eprintln!("reformatted: {path_str}");
        }
    }

    if format_diff {
        // --diff: exit 0 regardless (errors already reported above).
        if !errors.is_empty() {
            return Ok(true);
        }
        return Ok(false);
    }

    if format_json && check_only {
        println!("{}", serde_json::to_string(&check_results).unwrap());
        if !errors.is_empty() || needs_format > 0 {
            return Ok(true);
        }
        return Ok(false);
    }

    if !errors.is_empty() {
        return Err(errors.join("\n"));
    }

    if check_only && needs_format > 0 {
        eprintln!(
            "\n\x1b[35mzz: {} file(s) need formatting (run `zz fmt` to fix)\x1b[0m",
            needs_format
        );
    } else if needs_format == 0 && !check_only {
        eprintln!("zz: all files already formatted");
    }

    Ok(needs_format > 0)
}
