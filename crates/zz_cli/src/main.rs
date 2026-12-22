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
pub(crate) use crate::commands::helpers::{extract_feature_flags, resolve_run_entry, USAGE};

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
        Some("build") => match commands::build::build_cmd(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        },
        Some("profile") => match commands::build::profile_cmd(rest) {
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
        Some("fmt") => commands::fmt::fmt_cmd(rest),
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
