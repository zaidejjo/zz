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

use std::sync::Arc;

use zz_arena::ScopedBump;
use zz_diag_core::{LevelSet, LintGroup, LintLevel};
use zz_frontend::diag::{
    error_at, error_code_kind, error_code_lookup, render_to_string, ColorMode, ErrorCode, Files,
    ALL_ERROR_CODES,
};
use zz_frontend::span::Span;
use zz_runtime::{Interp, Value};

use zz_build::backend::compile_frontend_once;
use zz_build::backend::{run_chunks, seed_interp, SeedInputs};
use zz_build::backend::{Backend, VmBackend};
use zz_build::NoopObserver;
use zz_ir::{codec, raise, verify};
use zz_session::Session;
use zz_test_runner::{enforce_project_zz, load_vm_plugins};

pub(crate) const VERSION: &str = env!("CARGO_PKG_VERSION");

const USAGE: &str = "\
zz — the ZZ programming language

USAGE:
    zz                            start the interactive REPL
    zz eval <source>              evaluate source and print the result
    zz run [<file.zz>]            type-check and run a file (defaults to the
                                   project entry when omitted inside a project)
    zz run --watch [<file.zz>]    hot reload: re-check and restart on save
                                   (VM only; broken edits keep serving)
    zz run --bytecode [<file>]    run via .zzc bytecode (compiles .zz, or
                                  loads .zzc directly with no frontend)
    zz dis [<file.zzc|file.zz>]   disassemble bytecode to stable text
    zz dis --vm [--stats] [file]  print the VM chunk (ops, or per-class mix)
    zz test <file.zz | dir>       run @test-annotated functions
    zz bench <file.zz | dir>      run @bench-annotated functions and report timings
    zz cover [<file.zz>]          run a program and report line coverage
    zz check [FLAGS] [PATH]       scan for errors/warnings (file or directory)
    zz fix [FLAGS] [PATH]         apply auto-fixes (shortcut for check --fix)
    zz fmt [FLAGS] [PATH]         format ZZ source files in-place
    zz build [FLAGS] [<file.zz>]  compile a native binary (cached; defaults
                                   to the project entry when omitted inside
                                   a project)
    zz build --emit-ir -o <f.zzc> emit .zzc bytecode instead of a binary

PACKAGE MANAGER:
    zz init [--template T]        initialize zz.toml + src/main.zz in cwd
    zz new <name> [--template T]  create a new project (git init -b main)
                                  template: cli|lib|web|plugin, pkg:NAME,
                                  git URL, or PATH
                                  flags: --force (non-empty dir), --no-git
    zz add <pkg>[@ver]            add a dependency to zz.toml
    zz install, zz i              resolve deps, fetch into CAS, link
    zz install --path <dir|file|pkg>
                                  build from source (release) and install the
                                  binary into ~/.zz/bin; a bare package name
                                  is fetched from the registry first
    zz install --allow-source-builds
                                permit transitive native source builds
    zz install --allow-hooks    permit legacy [native] build hooks (direct only)
    zz remove <pkg>               remove a dependency
    zz update [pkg]               re-resolve floating versions
    zz clean [--deps]             remove build outputs (plus vendor/ + lock)
    zz cache gc                   garbage-collect unused CAS entries
    zz cache clean                clear build cache
    zz setup [--yes]              create ~/.zz/bin, wire PATH + completions
    zz setup --dry-run            verify shell integration (no changes)
    zz toolchain install          download a pinned Zig C backend into ~/.zz/toolchain
    zz toolchain status           installed versions, pin, active backend
    zz completion [shell]         print shell completion (bash|zsh|fish|powershell)
    zz upgrade [--dry-run]         self-update zz + zz-lsp from GitHub releases
    zz doctor [--fix]              audit the toolchain (binary, clang, shell, git, registry)

REGISTRY (see `zz pm --help` for full flags):
    zz deps tree [--depth N]      print the dependency tree
    zz deps why <pkg>             show why a package is depended on
    zz outdated                   locked vs wanted vs latest per dep
    zz audit                      verify pins + native closure (hash? licensed? drift? hooks?)
    zz generate-wrapper [--check] generate src/<pkg>.zz wrappers from plugin.zzi
    zz plugin test [<dir>]        run a plugin's tests under both engines
    zz search <query>             search the package registry
    zz info <pkg>                 show package metadata and versions
    zz login [--browser]          authenticate for publishing
    zz publish [--dry-run]        validate, pack, and upload to the registry

BUILD MODES (single Clang backend, always a native binary):
     zz build <file.zz>           static build (ThinLTO, DCE, stripped) — the default
     zz build --dynamic <file.zz> debug build (-O0 -g, fast, dynamic)
     zz build -p <file.zz>        release build (-O3 -flto=thin, dynamic, stripped)
     zz build -p --full <file.zz> max optimization (full LTO + DCE + strip); with `-- <args>` adds PGO training
     zz build --static <file.zz>  static build, explicit (same as the default; errors where static is impossible)
     zz build --pgo <file.zz>     PGO build (profile-guided, native host only)
     zz profile [<file.zz>] [-- args]
                                  PGO end to end: instrument → train → optimize
     zz build --target <triple> <file.zz>
                                  cross build via clang --target= (drops -march=native)

FLAGS:
    --check, -c        with fmt ONLY, check formatting without writing (exit 1 if changed)
    --stdin            with fmt, read source from stdin and write formatted to stdout
    --fix, -f          apply safe auto-fixes (typo replacements, field corrections)
    --hard             with --fix, apply ALL fixes including ambiguous ones (no prompts);
                       with --check, warnings also fail the check
    --interactive, -i  with --fix, prompt for ambiguous fixes interactively
    --native           with run/test, use the native AOT compiler instead of the VM
                         (test: per-file dev build, one process per test)
    --embed <dir>      with run/build, serve (VM) or bake (native) a static asset
                       directory, readable at runtime via `fs.embedfs()`
    --watch            with run, hot reload on save (VM only; re-checks,
                       broken edits keep the previous generation serving)
    --clear            with run --watch, clear the screen on every restart
    --debounce <ms>    with run --watch, quiet period before restart
                       (default 150)
    --watch-ignore <glob>
                       with run --watch, skip paths matching the glob
                       (repeatable; `*` spans directories)
    -p, --release      with build, full optimization (-O3 -flto=thin, dynamic, stripped)
    --static           with build, static self-contained binary (the default; explicit use errors where static is impossible)
    --dynamic          with build, dynamic debug build (-O0 -g, fast); falls back automatically where static is impossible
    --full             with build, max optimization: full LTO (-O3, DCE, stripped); with `-- <args>` runs PGO training first
    -o, --output <name> with build/run --native, name the output binary
                          (bare name stays in the project bin/ or standalone
                          CWD; path is used as-is)
    --pgo              with build, profile-guided optimization build (native host only)
    --target <triple>  with build, cross-compile via clang --target= (same flags as without -p, minus -march=native)
    --cc <clang|zig>   with build, select the Clang provider
    --dry-run          with setup/upgrade, report status without changing anything
                       (--check kept as a deprecated alias until 0.3)
    --allow-source-builds
                        with build/install, compile transitive native deps
                        from source when no prebuilt covers the host tag
    --allow-hooks       with build/install, run legacy [native] build hooks
                        (direct deps only; transitive hooks always error)
    --verbose          with build, print the exact clang command line
    --template <T>     with init/new, template: cli (default), lib, or web
    --git <url>        with add, git URL for dependency
    --rev <rev>        with add, git revision (branch, tag, or commit)
    --path <path>      with add, local path dependency
    --registry <url>   with add/install/search/info/login/publish/update,
                       registry base URL (default: ZZ_REGISTRY or the public registry)
    --limit <n>        with search, max results (default 20)
    --dry-run          with publish, validate + pack without uploading
    --artifact-dir <dir>
                        with publish, verify per-tag prebuilt tarballs and
                        print the [native.prebuilt] stanza
    --skip-tests       with publish, skip the `zz test` gate (native pkgs)
    --browser          with login, print the OAuth URL before prompting
    --author <name>    with init/new, package author (repeatable, comma-split)
    --description <t>  with init/new, package description
    --license <spdx>   with init/new, package license (e.g. MIT)
    --repo <url>       with init/new, package repository URL
    --help, -h         show this help
    --version, -V      show version

FIX SAFETY:
    Safe fixes (single unambiguous match) are applied automatically with --fix.
    Ambiguous fixes (multiple candidates) require --hard or --interactive (-i).

PATH can be a single .zz file or a directory (recursively scans all .zz files).
Defaults to `.` (current directory) if omitted.

EXAMPLES:
    zz init                           initialize project in current directory
    zz new myapp                      create new project 'myapp'
    zz new mylib --template lib       create new library project
    zz add foo@^1.2.0                 add semver-range dependency
    zz add bar --git URL --rev main   add git dependency
    zz add baz --path ../baz          add path dependency
    zz add qux                        add via local registry alias (~/.zz/registry.toml)
    zz registry add qux --path ../qux  register a local alias (no server; share the file via dotfiles)
    zz registry list                  list local aliases
    zz install                        resolve and fetch all dependencies
    zz install --path .               build this project and install it to ~/.zz/bin
    zz remove foo                     remove a dependency
    zz check .                       scan current directory
    zz check src/ --fix             fix all safe issues in src/
    zz fix hello.zz                  fix a single file
    zz check --fix --hard src/       force-apply all fixes, no prompts
    zz check --fix -i src/           interactive mode for ambiguous fixes
    zz fmt .                         format all .zz files in current directory
    zz fmt -c src/                   check formatting without writing
    zz fmt --stdin < file.zz         format a single file via stdin/stdout
    zz build hello.zz                dev build (dynamic)
    zz build -p hello.zz             release build (dynamic, optimized)
    zz build --static hello.zz       static build, explicit (self-contained)
";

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
        Some("run") => {
            if help_before_entry(rest) {
                print_run_help();
                return ExitCode::SUCCESS;
            }
            // Feature-gated dependencies (#488): strip the flags before
            // file/arg parsing, then thread the selection through every
            // run path (VM, bytecode, native, watch, cache key).
            let (features, run_args) = match extract_feature_flags(rest) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    eprintln!("zz: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let rest = run_args.as_slice();
            let native = rest.iter().any(|a| a == "--native");
            let bytecode = rest.iter().any(|a| a == "--bytecode");
            let watching = rest.iter().any(|a| a == "--watch");
            let daemon_native = rest.iter().any(|a| a == "--daemon");
            let explain_inference = rest.iter().any(|a| a == "--explain-inference");
            if explain_inference {
                std::env::set_var("ZZ_EXPLAIN_INFERENCE", "1");
            }
            if daemon_native && !native {
                eprintln!("zz: `--daemon` requires `--native`");
                return ExitCode::FAILURE;
            }

            let embed = parse_flag_value(rest, "--embed").map(std::path::PathBuf::from);
            // `-o` / `--output` names the published binary, `--native`
            // only: VM runs forward everything after the file to the
            // script untouched.
            let output = if native {
                parse_flag_value(rest, "--output")
                    .or_else(|| parse_flag_value(rest, "-o"))
                    .map(std::path::PathBuf::from)
            } else {
                None
            };
            // Strip `--embed <dir>` / `--embed=<dir>` (and `--native` /
            // `--bytecode`, plus `-o <name>` for native) so neither the
            // loader nor the script sees them as paths/args.
            let mut args: Vec<String> = strip_flag_value(rest, "--embed", "--native");
            args.retain(|a| a != "--bytecode" && a != "--explain-inference");
            if native {
                args = strip_output_flag(&args);
            }
            let script_args = args.get(1..).unwrap_or(&[]).to_vec();
            let file = args.iter().find(|a| !a.starts_with('-'));
            if native && bytecode {
                eprintln!("zz: cannot combine `--native` and `--bytecode`");
                return ExitCode::FAILURE;
            }
            if watching {
                // Hot reload is an interpreter loop: native rebuilds are
                // minutes, not milliseconds. Bytecode is excluded because a
                // watch child replays a fresh `run` invocation, which would
                // Bytecode is excluded because a watch child replays a fresh
                // `run` invocation, which would re-pay the .zzc round trip on
                // every restart.
                if native || bytecode {
                    eprintln!("zz: `--watch` supports VM runs only, not `--native` / `--bytecode`");
                    return ExitCode::FAILURE;
                }
                let (flags, child_rest) = match watch::parse_watch_flags(&args) {
                    Ok(parsed) => parsed,
                    Err(msg) => {
                        eprintln!("zz: {msg}");
                        return ExitCode::FAILURE;
                    }
                };
                // Child replays this exact `run` invocation minus the
                // watch-only flags (plus `--embed`, re-attached below).
                let file = child_rest.iter().find(|a| !a.starts_with('-'));
                let resolved = match resolve_run_entry(
                    file,
                    "zz run --watch [<file.zz>]",
                    "provide the path to a .zz file to execute",
                ) {
                    Ok(r) => r,
                    Err(msg) => {
                        eprintln!("zz: {msg}");
                        return ExitCode::FAILURE;
                    }
                };
                let mut child_argv = vec!["run".to_string()];
                child_argv.extend(child_rest);
                if let Some(dir) = &embed {
                    child_argv.push("--embed".to_string());
                    child_argv.push(dir.to_string_lossy().into_owned());
                }
                push_feature_flags(&mut child_argv, &features);
                match watch::run_watch(resolved, child_argv, embed, flags) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(msg) => {
                        eprintln!("zz: {msg}");
                        ExitCode::FAILURE
                    }
                }
            } else if native {
                if daemon_native {
                    let resolved = match resolve_run_entry(
                        file,
                        "zz run --native --daemon [<file.zz>]",
                        "provide the path to a .zz file to compile and execute",
                    ) {
                        Ok(r) => r,
                        Err(msg) => {
                            eprintln!("zz: {msg}");
                            return ExitCode::FAILURE;
                        }
                    };
                    let p = std::path::Path::new(&resolved);
                    match crate::daemon::daemon_build(p) {
                        Ok(bin) => {
                            let code = match zz_build::exec_binary(&bin, &script_args) {
                                Ok(c) => c,
                                Err(e) => {
                                    eprintln!("zz: {e}");
                                    return ExitCode::FAILURE;
                                }
                            };
                            if code != 0 {
                                let hint = if code == 1 {
                                    "hint: the program stopped on a runtime error; see the `zz error:` line above"
                                } else {
                                    "hint: the program may have crashed (signal or abort); re-run with `zz run` (VM) to compare behavior"
                                };
                                eprintln!("native program exited with code {code}\n{hint}");
                                return ExitCode::FAILURE;
                            }
                            return ExitCode::SUCCESS;
                        }
                        Err(msg) => {
                            eprintln!("zz: {msg}");
                            return ExitCode::FAILURE;
                        }
                    }
                }

                match run_native(file, &script_args, embed, output, &features) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(msg) => {
                        eprintln!("zz: {msg}");
                        ExitCode::FAILURE
                    }
                }
            } else if bytecode {
                let result = run_bytecode(file, &script_args, embed, &features);
                zz_runtime::vm::stats::dump_if_enabled();
                match result {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(msg) => {
                        eprintln!("zz: {msg}");
                        ExitCode::FAILURE
                    }
                }
            } else {
                // Default engine: bytecode VM (run_typed).
                let result = run_file(file, &script_args, embed, &features);
                zz_runtime::vm::stats::dump_if_enabled();
                match result {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(msg) => {
                        eprintln!("zz: {msg}");
                        ExitCode::FAILURE
                    }
                }
            }
        }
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

        Some("check") => {
            // `--help` must short-circuit every subcommand (#586): `check`
            // scans a whole tree, `fix` rewrites files and `fmt` rewrites
            // files — none of them may run when the user asked for usage.
            if wants_help(rest) {
                print_subcommand_help("check");
                return ExitCode::SUCCESS;
            }
            // Feature gates (#488): strip before the path/flags split.
            let (features, check_args) = match extract_feature_flags(rest) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    eprintln!("zz: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let rest = check_args.as_slice();
            // Parse --watch / --clear / --debounce / --watch-ignore before
            // the --format / --color loop so they are stripped from the
            // args passed to check_or_fix_path.
            let (watch_flags, rest) = match crate::watch::parse_check_watch_flags(rest) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    eprintln!("zz: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let (color_mode, rest_colorless) = match extract_color_flag(&rest) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    eprintln!("zz: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            // Lint levels: `--allow <group>`, `--deny <group>`, `--warn <group>`
            // (group in {unused, match, naming, style}). Defaults every group to Warn.
            let mut levels = LevelSet::default();
            let mut rest_filtered: Vec<String> = Vec::with_capacity(rest_colorless.len());
            let mut rest_iter = rest_colorless.iter().peekable();
            let mut format_value: Option<String> = None;
            while let Some(a) = rest_iter.next() {
                if a == "--allow" || a == "--deny" || a == "--warn" {
                    let level = match a.as_str() {
                        "--allow" => LintLevel::Allow,
                        "--deny" => LintLevel::Deny,
                        _ => LintLevel::Warn,
                    };
                    let Some(group_str) = rest_iter.next() else {
                        eprintln!("zz: `{a}` requires a lint group (unused, match, naming, style)");
                        return ExitCode::FAILURE;
                    };
                    let group = match group_str.as_str() {
                        "unused" => LintGroup::Unused,
                        "match" => LintGroup::Match,
                        "naming" => LintGroup::Naming,
                        "style" => LintGroup::Style,
                        other => {
                            eprintln!(
                                "zz: unknown lint group `{other}` (expected unused, match, naming, style)"
                            );
                            return ExitCode::FAILURE;
                        }
                    };
                    levels.set(group, level);
                    continue;
                }
                if a == "--format" {
                    if let Some(v) = rest_iter.next() {
                        format_value = Some(v.clone());
                    }
                    continue;
                }
                if let Some(v) = a.strip_prefix("--format=") {
                    format_value = Some(v.to_string());
                    rest_filtered.push(a.clone());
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
            if flags.iter().any(|f| f == "--check" || f == "-c") {
                eprintln!(
                    "zz: `zz check --check` is not a flag\n\
                     hint: did you mean `zz fmt --check` (formatting dry-run)? \
                     `zz check` already checks without writing"
                );
                return ExitCode::FAILURE;
            }
            let has_fix = flags.contains(&"--fix".to_string());
            let has_hard = flags.contains(&"--hard".to_string());
            let has_interactive = flags.contains(&"--interactive".to_string());
            let has_stats = flags.contains(&"--stats".to_string());
            // Machine-readable diagnostics for tooling (and the
            // LSP-parity gate): `--format=json` or `--format json`
            // (the value was stripped above).
            let format_json = matches!(format_value.as_deref(), Some("json"));
            if format_value.is_some() && !format_json {
                eprintln!(
                    "zz: unknown `--format` value `{}` (expected `json`)\n\
                     hint: run `zz check --format json <path>`",
                    format_value.as_deref().unwrap_or_default()
                );
                return ExitCode::FAILURE;
            }
            if has_fix && format_json {
                eprintln!(
                    "zz: `--format json` cannot be combined with `--fix`\n\
                     hint: run plain `zz check --format json` for machine-readable diagnostics"
                );
                return ExitCode::FAILURE;
            }

            let interactive = has_fix && has_interactive && !has_hard;
            if watch_flags.watch {
                if let Err(msg) = crate::watch::check_watch(
                    &path,
                    has_fix,
                    interactive,
                    has_hard,
                    has_stats,
                    format_json,
                    color_mode,
                    &features,
                    watch_flags,
                ) {
                    eprintln!("zz: {msg}");
                    ExitCode::FAILURE
                } else {
                    ExitCode::SUCCESS
                }
            } else {
                match check_or_fix_path(
                    &path,
                    has_fix,
                    interactive,
                    has_hard,
                    has_stats,
                    format_json,
                    color_mode,
                    &features,
                    levels,
                ) {
                    Ok(()) => ExitCode::SUCCESS,
                    Err(msg) => {
                        eprintln!("zz: {msg}");
                        ExitCode::FAILURE
                    }
                }
            }
        }
        Some("fix") => {
            // `--help` prints usage and exits without touching a single
            // file (#586): the old behavior parsed `--help` as a flag,
            // defaulted the path to `.` and rewrote the whole project.
            if wants_help(rest) {
                print_subcommand_help("fix");
                return ExitCode::SUCCESS;
            }
            let (path, flags) = parse_path_and_flags(rest);
            let has_hard = flags.contains(&"--hard".to_string());
            let has_interactive = flags.contains(&"--interactive".to_string());
            let interactive = has_interactive && !has_hard;
            let (color_mode, _) = match extract_color_flag(&flags) {
                Ok(parsed) => parsed,
                Err(msg) => {
                    eprintln!("zz: {msg}");
                    return ExitCode::FAILURE;
                }
            };
            let levels = LevelSet::default();
            match check_or_fix_path(
                &path,
                true,
                interactive,
                has_hard,
                false,
                false,
                color_mode,
                &zz_pm::manifest::FeatureSelection::default(),
                levels,
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => {
                    eprintln!("zz: {msg}");
                    ExitCode::FAILURE
                }
            }
        }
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

/// Split args into flags (--flag items) and path (last non-flag arg).
/// Flags must precede the path: `zz check --fix src/`.
/// Short aliases are normalized per command: `-i` → `--interactive`,
/// `-f` → `--fix`. `-c` is a `fmt`-only alias for `--check` and is kept
/// verbatim here so other commands can reject it with a helpful error.
fn parse_path_and_flags(args: &[String]) -> (Option<String>, Vec<String>) {
    let mut path = None;
    let mut flags = Vec::new();
    for a in args {
        if a == "-i" {
            flags.push("--interactive".to_string());
        } else if a == "-f" {
            flags.push("--fix".to_string());
        } else if a.starts_with("--") || a.starts_with('-') {
            flags.push(a.clone());
        } else {
            // Last non-flag wins as path.
            path = Some(a.clone());
        }
    }
    (path, flags)
}

/// True when the argument list asks for usage instead of an action.
///
/// `--help`/`-h` must be handled *before* path resolution: `check`, `fix`
/// and `fmt` all default their path to `.`, so an unhandled `--help` used
/// to scan or rewrite the whole project instead of printing usage (#586).
fn wants_help(args: &[String]) -> bool {
    args.iter().any(|a| a == "--help" || a == "-h")
}

/// Extract `--color`/`--color=<value>` from args, returning the resolved
/// `ColorMode` together with the remaining args (color entries removed).
/// Shared by `check` and `fix` so the flag is parsed in one place (#D4).
fn extract_color_flag(args: &[String]) -> Result<(ColorMode, Vec<String>), String> {
    let mut color_mode = ColorMode::Auto;
    let mut remaining = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--color" {
            let v = match args.get(i + 1) {
                Some(s) => s.as_ref(),
                None => {
                    return Err(
                        "zz: `--color` requires a value (`auto`, `always`, or `never`)".to_string(),
                    )
                }
            };
            color_mode = match v {
                "auto" => ColorMode::Auto,
                "always" => ColorMode::Always,
                "never" => ColorMode::Never,
                other => {
                    return Err(format!(
                    "zz: unknown `--color` value `{other}` (expected `auto`, `always`, or `never`)"
                ))
                }
            };
            i += 2;
            continue;
        } else if let Some(v) = a.strip_prefix("--color=") {
            color_mode = match v {
                "auto" => ColorMode::Auto,
                "always" => ColorMode::Always,
                "never" => ColorMode::Never,
                other => {
                    return Err(format!(
                    "zz: unknown `--color` value `{other}` (expected `auto`, `always`, or `never`)"
                ))
                }
            };
            i += 1;
            continue;
        }
        remaining.push(a.clone());
        i += 1;
    }
    Ok((color_mode, remaining))
}

/// Print the usage text of a subcommand on stdout.
///
/// Each subcommand gets its own block (flags differ per command); unknown
/// commands fall back to the top-level usage.
fn print_subcommand_help(cmd: &str) {
    let text = match cmd {
        "check" => {
            "\
usage: zz check [FLAGS] [PATH]

Scan ZZ sources for errors and warnings. Nothing is written unless --fix is
given.

FLAGS:
  --fix, -f          apply safe auto-fixes while checking
  --hard             with --fix, apply ALL fixes including ambiguous ones (no prompts)
  --interactive, -i  with --fix, prompt for ambiguous fixes interactively
  --stats            print per-file check statistics
  --format json      machine-readable diagnostics on stdout
  --features <list>  enable project features (comma-separated; repeatable)
  --all-features     enable every declared [features] entry
  --watch            re-check whenever any .zz file under PATH changes
  --clear            clear screen before each re-check
  --debounce <ms>    debounce delay in ms for re-checks (default: 150)
  --watch-ignore <glob>  ignore files matching glob (repeatable)
  -h, --help         show this help

PATH can be a single .zz file or a directory (recursively scans all .zz files).
Defaults to `.` (current directory) if omitted.
"
        }
        "fix" => {
            "\
usage: zz fix [FLAGS] [PATH]

Apply auto-fixes (shortcut for `zz check --fix`).

FLAGS:
  --hard             apply ALL fixes including ambiguous ones (no prompts)
  --interactive, -i  prompt for ambiguous fixes interactively
  -h, --help         show this help

PATH can be a single .zz file or a directory (recursively fixes all .zz files).
Defaults to `.` (current directory) if omitted.

FIX SAFETY:
  Safe fixes (single unambiguous match) are applied automatically.
  Ambiguous fixes (multiple candidates) require --hard or --interactive (-i).
"
        }
        "fmt" => {
            "\
usage: zz fmt [FLAGS] [PATH]

Format ZZ source files in place.

FLAGS:
  --check, -c        check formatting without writing (exit 1 if changed;
                     read-only: never touches source files or the cache)
  --config <path>    path to zzfmt.toml (or directory containing one);
                     defaults to discovering zzfmt.toml / zz.toml [fmt]
  --format json      machine-readable --check output (JSON array on stdout)
  --range start:end  format only lines start..=end (1-indexed)
  --stdin            read source from stdin and write formatted to stdout
  --diff             print unified diffs to stdout, exit 0 regardless
  -h, --help         show this help

PATH can be a single .zz file or a directory (recursively formats all .zz files).
Defaults to `.` (current directory) if omitted.

Configuration is loaded from `zzfmt.toml` (or `[fmt]` table in `zz.toml`)
discovered by walking up from the target path. Supported keys:
line_width, indent_width, use_tabs, line_ending (lf|crlf),
trailing_comma (never|always|multiline), semicolons (auto|always|never),
collapse_blank_lines, trailing_newline.

With --check, unformatted files are reported as warnings (with a diff preview)
and parse/verification failures as errors. Exit 0 iff every file is formatted
and no errors occurred; exit 1 otherwise.
"
        }
        "plugin" => {
            "\
usage: zz plugin test [<plugin-dir>]

Run a plugin's ZZ tests under both engines (VM dlopen + AOT static) and
report per-engine results. Exit 0 iff both engines pass.

This scaffolds a throwaway consumer that path-depends on the plugin,
installs it (building the native artifact), then runs `zz test` (VM) and
`zz test --engine native` (AOT).

FLAGS:
  -h, --help   show this help
"
        }
        _ => USAGE,
    };
    print!("{text}");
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

/// Convert a byte offset into a 1-based `(line, column)` pair.
///
/// The fix report used to print the raw byte offset where a line number was
/// expected (`two.zz:56` for an 8-line file), which is misleading when
/// reviewing what a fix changed (#586).
fn line_col(source: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(source.len());
    let before = &source[..clamped];
    let line = before.matches('\n').count() + 1;
    let col = before
        .rsplit('\n')
        .next()
        .map(|last| last.chars().count() + 1)
        .unwrap_or(1);
    (line, col)
}

/// A `.zz` program ready to execute: loaded modules, HIR types, and a
/// fully seeded interpreter (natives, consts, pure-ZZ stdlib, aliases).
pub(crate) struct PreparedRun {
    pub(crate) interp: Interp,
    pub(crate) programs: Vec<zz_frontend::ast::Program>,
    pub(crate) files: Vec<(String, String)>,
    pub(crate) types:
        std::sync::Arc<std::collections::HashMap<zz_checker::SpanKey, zz_checker::Type>>,
    /// Function name → interned `Symbol` id, used by the VM compiler to
    /// resolve expression span types (e.g. enum construction). Built by the
    /// checker that produced `types`; the two maps share symbol ids.
    pub(crate) symbol_map: std::collections::HashMap<String, u32>,
    pub(crate) structs: std::collections::HashMap<String, zz_checker::StructSig>,
    pub(crate) enums: std::collections::HashMap<String, zz_checker::EnumSig>,
    /// Checker per-node resolutions from the merge check, threaded to the VM
    /// compiler and `run_typed`.
    pub(crate) resolutions: std::sync::Arc<zz_checker::Resolutions>,
    /// func name → interned Symbol id, so `Compiler::type_of` can resolve a
    /// call's span to its resolved type (drives `sqlz.query` struct mapping
    /// and any other type-at-span lookups during VM execution).
    funcs: std::collections::HashMap<String, zz_checker::FuncSig>,
    entry_path: String,
    /// Threaded out for the run cache: interpreter inputs that cannot be
    /// derived from `.zzc` bytes (stored in `meta.json` on a miss).
    consts: std::collections::HashMap<String, f64>,
    import_aliases: std::collections::HashMap<String, String>,
    stdlib_aliases: Vec<(String, String)>,
    /// Scoped-stdlib inputs: every stdlib module imported anywhere in the
    /// closure (any import kind) + selective/wildcard replays for bare-name
    /// natives. Hits execute only these modules' pure-ZZ programs.
    stdlib_modules: Vec<String>,
    stdlib_selectives: zz_loader::StdlibSelectives,
    stdlib_wildcards: Vec<String>,
}

/// Seed an interpreter: native dispatch, math constants, pure-ZZ
/// stdlib programs, and import-alias mirrors. Shared by `run` and the
/// `.zzc` loader (which supplies stdlib natives and empty maps).
#[allow(clippy::too_many_arguments)]
fn setup_interp(
    natives: std::collections::HashMap<String, zz_runtime::NativeEntry>,
    loaded_consts: &std::collections::HashMap<String, f64>,
    import_aliases: std::collections::HashMap<String, String>,
    stdlib_aliases: &[(String, String)],
    project_root: &std::path::Path,
    plugin_funcs: &[(String, zz_checker::FuncSig)],
    script_args: &[String],
    embed: Option<&std::path::Path>,
    mut timer: Option<&mut zz_run_cache::StageTimer>,
    // Scoped pure-ZZ stdlib: loader-module namespaces to execute
    // (`None` = all, for the `.zzc` loader which lacks import info).
    // Unimported stdlib code is unreachable by checked programs; the
    // runtime dependency closure comes from
    // `zz_stdlib::stdlib_program_closure`.
    stdlib_filter: Option<&[String]>,
) -> Result<Interp, String> {
    let mut natives = natives;
    let first_try = match crate::load_vm_plugins(project_root, &mut natives, plugin_funcs) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("zz: warning: {e}");
            0
        }
    };
    if !plugin_funcs.is_empty() && first_try == 0 {
        zz_build::ensure_native_hooks(project_root);
        if let Err(e) = crate::load_vm_plugins(project_root, &mut natives, plugin_funcs) {
            eprintln!("zz: warning: {e}");
        }
    }

    if let Some(t) = timer.as_mut() {
        t.stage("vm plugins");
    }

    let mut interp = Interp::with_natives(natives);
    interp.args = script_args.to_vec();
    // Selective-import aliases for bare generic-function calls (see
    // LoadResult::import_aliases): the VM compiler emits no code for
    // import statements, so the runtime map would otherwise stay empty.
    interp.import_aliases = import_aliases;

    // `--embed <dir>`: serve the asset tree to `fs.embedfs()` for this run.
    if let Some(dir) = embed {
        let files = zz_build::collect_embed(dir)?;
        zz_stdlib::natives::fs::vfs::set_embed(
            files
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>(),
        );
    }

    // Inject math constants as static float values in the runtime env.
    // This avoids the zero-arg native function indirection — `PI` resolves
    // directly to `Value::Float(3.14159…)` without a function call.
    // Three forms are injected so all reference styles work:
    //   - `std.math.PI`  — fully qualified
    //   - `math.PI`      — module namespace (import std.math)
    //   - `PI`           — bare (import std.math(PI))
    // The checker gates which names are actually accessible per-module,
    // so injecting all bare forms here is safe.
    for (key, val) in zz_stdlib::stdlib_consts() {
        interp.env.define(&key, Value::Float(val));
        if let Some(rest) = key.strip_prefix("std.") {
            interp.env.define(rest, Value::Float(val));
        }
        // Bare name: `std.math.PI` → `PI`
        if let Some(bare) = key.rsplit('.').next() {
            interp.env.define(bare, Value::Float(val));
        }
    }
    // Also inject any aliased constants from selective imports
    // (e.g. `import std.math(PI as pi)` → inject `pi`).
    for (name, val) in loaded_consts {
        interp.env.define(name, Value::Float(*val));
    }

    // Run the needed pure-ZZ stdlib programs (scoped by imports when
    // known). These populate the environment with functions written in
    // ZZ (e.g. vec.map, math.sum) that extend the native stdlib. Must
    // happen before user code so the functions are available when user
    // modules reference them. Programs compile lazily per slot, so an
    // import-free program compiles zero stdlib sources.
    let wanted: Vec<usize> = match stdlib_filter {
        Some(modules) => zz_stdlib::stdlib_program_closure(modules),
        None => (0..zz_stdlib::zz_stdlib_program_count()).collect(),
    };
    for idx in wanted {
        match zz_stdlib::zz_stdlib_program_at(idx) {
            Ok(zz_prog) => {
                if let Err(e) = interp.run_typed_with_resolutions(
                    &zz_prog.program,
                    std::sync::Arc::new(zz_prog.types.clone()),
                    zz_prog.symbol_map.clone(),
                    zz_prog.structs.clone(),
                    zz_prog.enums.clone(),
                    std::sync::Arc::new(zz_prog.resolutions.clone()),
                ) {
                    eprintln!("zz: pure-ZZ stdlib error: {e:?}");
                    return Err("stdlib initialization failed".to_string());
                }
            }
            Err(e) => {
                eprintln!("zz: pure-ZZ stdlib module {idx} failed to compile: {e}");
                return Err("stdlib initialization failed".to_string());
            }
        }
    }
    if let Some(t) = timer {
        t.stage("pure-ZZ stdlib");
    }
    // Mirror pure-ZZ Env bindings for `import std.X as alias` renames
    // (e.g. `colors.red` → `cl.red`). Natives are already aliased via
    // `loaded.natives`; pure-ZZ funcs live in Env and need the same.
    {
        let snap = interp.env.flatten();
        for (module, ns) in stdlib_aliases {
            let src_prefix = module.rsplit('.').next().unwrap_or(module);
            if ns == src_prefix {
                continue;
            }
            for (k, v) in &snap {
                if k == src_prefix || k.starts_with(&format!("{src_prefix}.")) {
                    let alias_key = if k == src_prefix {
                        ns.clone()
                    } else {
                        format!("{ns}{}", &k[src_prefix.len()..])
                    };
                    interp.env.define(&alias_key, v.clone());
                }
            }
        }
    }
    Ok(interp)
}

/// Load, check, and seed a `.zz` program for execution.
pub(crate) fn prepare_run(
    path: &str,
    script_args: &[String],
    embed: Option<std::path::PathBuf>,
) -> Result<PreparedRun, String> {
    prepare_run_with_features(
        path,
        script_args,
        embed,
        &zz_pm::manifest::FeatureSelection::default(),
    )
}

/// [`prepare_run`] with an explicit feature selection (#488).
pub(crate) fn prepare_run_with_features(
    path: &str,
    script_args: &[String],
    embed: Option<std::path::PathBuf>,
    features: &zz_pm::manifest::FeatureSelection,
) -> Result<PreparedRun, String> {
    let script_path = std::path::Path::new(path);
    // Project root: walk up from the script (entry files usually live in
    // `src/`; `zz.lock` sits at the root). Falls back to the script dir.
    let project_root = zz_loader::find_project_root(script_path).unwrap_or_else(|| {
        script_path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf()
    });
    // Fail fast on an unsatisfied `[package] zz` compiler requirement.
    enforce_project_zz(script_path)?;
    zz_loader::validate_feature_selection(script_path, features)?;
    // Discover plugin manifest signatures so `zz run` type-checks the
    // same dotted names the AOT path merges.
    let plugin_funcs = zz_build::discover_plugin_manifests(script_path);

    let loaded = if plugin_funcs.is_empty() {
        zz_loader::load_program_cached_with_features(script_path, features)?
    } else {
        zz_loader::load_program_cached_with_plugins_and_features(
            script_path,
            &plugin_funcs,
            features,
        )?
    };
    let mut has_errors = false;
    for e in &loaded.errors {
        let mut files = Files::new();
        let id = files.add(e.name.clone(), e.source.clone());
        eprint!(
            "{}",
            render_to_string(&files, id, &e.diags, ColorMode::Auto)
        );
        if e.diags
            .iter()
            .any(|d| d.severity == zz_frontend::diag::Severity::Error)
        {
            has_errors = true;
        }
    }
    if has_errors {
        return Err("program failed\n\n\
                   hint: fix the errors shown above and try again"
            .to_string());
    }

    // Build the typed program (HIR) to get the resolved type map.
    // The merged program is only used for type checking; execution still
    // runs each module's original program so top-level side effects
    // (imports, struct registrations) happen in dependency order.
    let merged_stmts: Vec<_> = loaded
        .programs
        .iter()
        .flat_map(|p| p.stmts.iter().cloned())
        .collect();
    let merged_span = loaded
        .programs
        .last()
        .map(|p| p.span)
        .unwrap_or(Span::new(0, 0));
    let merged = zz_frontend::ast::Program {
        stmts: merged_stmts,
        span: merged_span,
    };
    let zz_loader::LoadResult {
        programs,
        files,
        funcs,
        structs: _loaded_structs,
        aliases,
        enums: _loaded_enums,
        traits: _loaded_traits,
        trait_impls: _loaded_trait_impls,
        natives,
        consts,
        errors: _,
        stdlib_aliases,
        import_aliases,
        stdlib_modules,
        stdlib_selectives,
        stdlib_wildcards,
        ..
    } = loaded;
    let typed = zz_hir::build_program(
        &merged,
        std::collections::HashMap::new(),
        funcs,
        _loaded_structs,
        aliases,
        _loaded_enums,
        _loaded_traits.clone(),
        _loaded_trait_impls.clone(),
    );
    // D5 R2: plain globals reachable from task.spawn must be `state`.
    let cg = zz_hir::callgraph::build_callgraph(&typed.program);
    let mut r2_errors: Vec<zz_frontend::diag::RawDiag> = Vec::new();
    zz_hir::callgraph::check_r2_globals_vs_tasks(&typed.program, &cg, &mut r2_errors);
    if !r2_errors.is_empty() {
        let mut msg = format!(
            "{} error(s) checking plain globals vs tasks:",
            r2_errors.len()
        );
        for d in &r2_errors {
            let code = d.code.map(|c| format!("[{c}] ")).unwrap_or_default();
            msg.push_str(&format!("\n{code}{}", d.message));
        }
        return Err(msg);
    }
    let interp = setup_interp(
        natives,
        &consts,
        import_aliases.clone(),
        &stdlib_aliases,
        &project_root,
        &plugin_funcs,
        script_args,
        embed.as_deref(),
        None,
        Some(&stdlib_modules),
    )?;
    Ok(PreparedRun {
        interp,
        programs,
        files,
        types: std::sync::Arc::new(typed.program.types),
        symbol_map: typed.program.symbol_map,
        structs: typed.program.structs,
        enums: typed.program.enums,
        resolutions: std::sync::Arc::new(typed.program.resolutions),
        funcs: typed.program.funcs,
        entry_path: path.to_string(),
        consts,
        import_aliases,
        stdlib_aliases,
        stdlib_modules,
        stdlib_selectives,
        stdlib_wildcards,
    })
}

/// Compile a prepared program's modules to IR bytes for the run cache.
/// `None` when any module fails to lower (caller skips storing).
/// Note: `run_typed` recompiles internally, so miss runs compile twice;
/// the execution path stays byte-identical to the uncached pipeline by
/// design (a hit-only `run_loaded_chunk` would risk execution divergence
/// where it matters least — cold runs).
fn compile_prep(prep: &PreparedRun) -> Option<Vec<Vec<u8>>> {
    let native_names: std::sync::Arc<std::collections::HashSet<String>> =
        std::sync::Arc::new(prep.interp.natives.keys().cloned().collect());
    let mut modules: Vec<Vec<u8>> = Vec::with_capacity(prep.programs.len());
    for program in &prep.programs {
        let chunk = zz_runtime::vm::Compiler::compile_program_typed_with_resolutions(
            program,
            prep.types.clone(),
            prep.symbol_map.clone(),
            prep.structs.clone(),
            prep.enums.clone(),
            native_names.clone(),
            prep.resolutions.clone(),
        );
        match zz_ir::lower::lower_typed(&chunk, &prep.funcs) {
            Ok(module) => modules.push(zz_ir::codec::encode(&module)),
            Err(_) => return None,
        }
    }
    Some(modules)
}

/// Run-cache metadata from a prepared program: interpreter inputs that
/// cannot be derived from `.zzc` bytes.
fn meta_from_prep(prep: &PreparedRun) -> zz_run_cache::RunMeta {
    zz_run_cache::RunMeta {
        consts: prep.consts.clone(),
        import_aliases: prep.import_aliases.clone(),
        stdlib_aliases: prep.stdlib_aliases.clone(),
        stdlib_modules: prep.stdlib_modules.clone(),
        stdlib_selectives: prep.stdlib_selectives.clone(),
        stdlib_wildcards: prep.stdlib_wildcards.clone(),
    }
}

/// Pre-compile the project entry into the run cache (install-time
/// prewarming, cargo-style): after this, the first `zz run` hits instead
/// of paying parse+check+compile — even-cold runs go warm speed.
/// Best-effort: lookup hits and disabled caches return silently; one line
/// prints only when compilation actually happened. Never runs user code
/// (`prepare_run` loads, checks and seeds — execution stays in `run`).
/// Never fails: any error means `zz run` will surface it properly there.
pub(crate) fn prewarm_run_cache(
    root: &std::path::Path,
    features: &zz_pm::manifest::FeatureSelection,
) {
    if !zz_run_cache::cache_enabled() {
        return;
    }
    let entry = match zz_build::resolve_entry(root) {
        Ok(p) => p,
        Err(_) => return, // no entry (lib-only package): nothing to warm
    };
    let plugin_funcs = zz_build::discover_plugin_manifests(&entry);
    let slug = match zz_run_cache::run_key_with_features(&entry, &plugin_funcs, None, features) {
        Ok(s) => s,
        Err(_) => return,
    };
    if zz_run_cache::lookup(&slug).is_some() {
        return;
    }
    let path = entry.to_string_lossy().into_owned();
    let prep = match prepare_run_with_features(&path, &[], None, features) {
        Ok(p) => p,
        Err(_) => return, // check errors: `zz run` reports them
    };
    if let Some(modules) = compile_prep(&prep) {
        zz_run_cache::store(&slug, &modules, &meta_from_prep(&prep));
        println!("pre-compiled entry cache for instant runs");
    }
}
pub(crate) fn render_eval_error(e: &zz_runtime::EvalError, name: &str, source: &str) -> String {
    if source.is_empty() {
        // Build a simple diagnostic string for bytecode-span-only errors.
        // The caller prints it once; do not eprintln! here (would duplicate).
        let mut s = format!(
            "error: {} (bytecode span {}..{})",
            e.message, e.span.start, e.span.end
        );
        for (fname, _) in &e.backtrace {
            if !fname.is_empty() {
                s.push_str(&format!("\n  at {fname}"));
            }
        }
        for note in &e.notes {
            s.push_str(&format!("\n  note: {note}"));
        }
        s
    } else {
        let mut files = Files::new();
        let id = files.add(name.to_string(), source.to_string());
        let mut diag = error_at(e.message.clone(), e.span);
        for (fname, _span) in &e.backtrace {
            if !fname.is_empty() {
                diag = diag.with_note(format!("  at {fname}"));
            }
        }
        for note in &e.notes {
            diag = diag.with_note(note.clone());
        }
        let diags = vec![diag];
        // Return the full formatted diagnostic; the caller prints it once.
        // Do not eprint! here (would duplicate the caller's eprintln!).
        render_to_string(&files, id, &diags, ColorMode::Auto)
    }
}

/// Print a non-unit program result, then auto-call `main()` when the
/// entry namespace defines it (with script args iff it takes params).
pub(crate) fn run_entry_main(
    interp: &mut Interp,
    last: Value,
    entry_path: &str,
    script_args: &[String],
    files: &[(String, String)],
) -> Result<(), String> {
    if last != Value::Unit {
        println!("{last}");
    }

    // Auto-call `main()` if defined in the entry file.
    // The entry file's namespace is its file stem (e.g. `myapp.zz` → `myapp`).
    let entry_ns = std::path::Path::new(entry_path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let main_key = format!("{entry_ns}.main");
    if let Some(fv) = interp.funcs.get(&main_key).cloned() {
        let span = Span::new(0, 0);
        // Pass script args only if main() accepts parameters.
        let call_args = if fv.params.is_empty() {
            vec![]
        } else {
            vec![Value::Array(std::sync::Arc::new(
                script_args
                    .iter()
                    .map(|a| Value::Str(a.clone().into()))
                    .collect(),
            ))]
        };
        match interp.call(Value::Func(fv), call_args, span) {
            Ok(v) => {
                // `func main() -> Result<(), E>`: `Err(e)` prints to stderr
                // and fails the run (exit 1). `Ok`/`Unit` are success.
                if let Value::Result(r) = v {
                    if let Err(e) = &*r {
                        eprintln!("{e}");
                        return Err(format!("main() returned an error: {e}"));
                    }
                }
            }
            Err(e) => {
                // Render against the entry file's real source (entry is
                // last in load order). An empty source would panic the
                // renderer on any non-empty error span.
                let (name, source) = files
                    .last()
                    .cloned()
                    .unwrap_or_else(|| (entry_path.to_string(), String::new()));
                return Err(render_eval_error(&e, &name, &source));
            }
        }
    }

    Ok(())
}

/// `zz run --bytecode <file>`: `.zz` compiles, round-trips through `.zzc`
/// bytes (decode + verify + raise), and executes with no AST-derived
/// structures on the execution path. `.zzc` loads straight from bytes
/// with no frontend at all.
fn run_bytecode(
    path: Option<&String>,
    script_args: &[String],
    embed: Option<std::path::PathBuf>,
    features: &zz_pm::manifest::FeatureSelection,
) -> Result<(), String> {
    // Per-invocation compilation unit: transient allocations are reclaimed in
    // O(1) on drop (plan #1).
    let mut work = ScopedBump::new();
    let path = resolve_run_entry(
        path,
        "zz run --bytecode [<file.zz|file.zzc>]",
        "provide a .zz file (round-trips through bytecode) or a .zzc file (loads directly)",
    )?;
    let path: &str = work.alloc_str(path.as_str());
    if path.ends_with(".zzc") {
        run_bytecode_file(path, script_args)
    } else {
        run_bytecode_zz(path, script_args, embed, features)
    }
}

fn run_bytecode_zz(
    path: &str,
    script_args: &[String],
    embed: Option<std::path::PathBuf>,
    features: &zz_pm::manifest::FeatureSelection,
) -> Result<(), String> {
    let mut prep = prepare_run_with_features(path, script_args, embed, features)?;
    let mut last = Value::Unit;
    for (i, program) in prep.programs.iter().enumerate() {
        let native_names: std::sync::Arc<std::collections::HashSet<String>> =
            std::sync::Arc::new(prep.interp.natives.keys().cloned().collect());
        let chunk = std::sync::Arc::new(
            zz_runtime::vm::Compiler::compile_program_typed_with_resolutions(
                program,
                prep.types.clone(),
                HashMap::new(),
                prep.structs.clone(),
                prep.enums.clone(),
                native_names,
                prep.resolutions.clone(),
            ),
        );
        // Serialize, then drop every AST-derived structure: from here on
        // only bytes-derived data may flow into execution.
        let module = zz_ir::lower::lower_typed(&chunk, &prep.funcs)
            .map_err(|e| format!("zz: ir lower failed: {e}"))?;
        let bytes = zz_ir::codec::encode(&module);
        drop(chunk);
        drop(module);
        let loaded = zz_ir::codec::decode(&bytes).map_err(|e| format!("zz: invalid .zzc: {e}"))?;
        zz_ir::verify::verify(&loaded).map_err(|e| format!("zz: .zzc verify failed: {e}"))?;
        let chunk =
            zz_ir::raise::raise(&loaded).map_err(|e| format!("zz: ir raise failed: {e}"))?;
        match prep.interp.run_loaded_chunk(&chunk) {
            Ok(v) => last = v,
            Err(e) => {
                let (name, source) = prep
                    .files
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| (path.to_string(), String::new()));
                return Err(render_eval_error(&e, &name, &source));
            }
        }
    }
    run_entry_main(
        &mut prep.interp,
        last,
        &prep.entry_path,
        script_args,
        &prep.files,
    )
}

fn run_bytecode_file(path: &str, script_args: &[String]) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("zz: cannot read {path}: {e}"))?;
    let loaded = zz_ir::codec::decode(&bytes).map_err(|e| format!("zz: invalid .zzc: {e}"))?;
    zz_ir::verify::verify(&loaded).map_err(|e| format!("zz: .zzc verify failed: {e}"))?;
    let chunk = zz_ir::raise::raise(&loaded).map_err(|e| format!("zz: ir raise failed: {e}"))?;
    // Bare interpreter: stdlib natives, no project context. The module
    // is self-contained; imports were resolved at compile time. Every
    // stdlib module namespace is registered (the `.zz` path does this
    // per import via the loader): over-approximation is safe here for
    // the same reason injecting all bare const forms is — the checker
    // already gated names at compile time.
    let project_root = std::path::Path::new(path)
        .parent()
        .unwrap_or(std::path::Path::new("."))
        .to_path_buf();
    let mut natives = zz_stdlib::natives::stdlib_natives();
    {
        let mut funcs = std::collections::HashMap::new();
        for module in zz_stdlib::STDLIB_MODULES {
            let ns = module.rsplit('.').next().unwrap_or(module);
            let _ = zz_stdlib::register_module_namespace(module, ns, &mut funcs, &mut natives);
        }
    }
    let empty_map = std::collections::HashMap::new();
    let mut interp = setup_interp(
        natives,
        &empty_map,
        std::collections::HashMap::new(),
        &[],
        &project_root,
        &[],
        script_args,
        None,
        None,
        None,
    )?;
    let last = match interp.run_loaded_chunk(&chunk) {
        Ok(v) => v,
        Err(e) => {
            return Err(render_eval_error(&e, path, ""));
        }
    };
    run_entry_main(
        &mut interp,
        last,
        path,
        script_args,
        &[(path.to_string(), String::new())],
    )
}

/// `zz dis <file>`: disassemble `.zzc` bytes (or a `.zz` program lowered
/// in memory) to stable text.
fn dis_file(path: Option<&String>, vm: bool, summary: bool) -> Result<(), String> {
    let usage = if vm {
        "zz dis --vm [--stats] [<file.zzc|file.zz>]"
    } else {
        "zz dis [<file.zzc|file.zz>]"
    };
    let path = resolve_run_entry(
        path,
        usage,
        "provide a .zzc file or a .zz file to disassemble",
    )?;
    let show_ops = !summary;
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
    let prep = prepare_run(&path, &[], None)?;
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
    let prep = prepare_run(path, &[], None)?;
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

/// Resolve the entry file for `run` / `run --native` / `build` when the
/// file argument is omitted: the conventional project entry (`src/main.zz`,
/// then `main.zz`) under the project discovered from the current working
/// directory. An explicit argument is returned unchanged (its owning
/// project — resolved from the source path itself — decides the output
/// destination; see [`zz_build::planned_dest_for`]).
fn resolve_default_entry(usage: &str, hint: &str) -> Result<String, String> {
    let cwd = std::env::current_dir().map_err(|e| format!("cannot get cwd: {e}"))?;
    let Some(root) = zz_loader::find_project_root(&cwd) else {
        return Err(format!(
            "missing file argument\n\nusage: {usage}\nhint: {hint}"
        ));
    };
    // resolve_entry carries actionable hints for every failure shape.
    Ok(zz_build::resolve_entry(&root)?
        .to_string_lossy()
        .into_owned())
}

/// Resolve the entry file for `run` / `run --native`: explicit argument
/// wins, otherwise [`resolve_default_entry`].
pub(crate) fn resolve_run_entry(
    path: Option<&String>,
    usage: &str,
    hint: &str,
) -> Result<String, String> {
    match path {
        Some(p) => Ok(p.clone()),
        None => resolve_default_entry(usage, hint),
    }
}

fn run_file(
    path: Option<&String>,
    script_args: &[String],
    embed: Option<std::path::PathBuf>,
    features: &zz_pm::manifest::FeatureSelection,
) -> Result<(), String> {
    // Per-invocation compilation unit: transient allocations are reclaimed in
    // O(1) on drop, so `zz run --watch` restarts and repeated `zz run`
    // calls in one process don't drift RSS (plan #1).
    let mut work = ScopedBump::new();
    let resolved = resolve_run_entry(
        path,
        "zz run [<file.zz>]",
        "provide the path to a .zz file to execute",
    )?;
    let path: &str = work.alloc_str(resolved.as_str());
    zz_loader::validate_feature_selection(std::path::Path::new(path), features)?;

    // One-time-compiler fast path: the key is content-addressed over the
    // whole closure, so a hit executes cached IR with no frontend work.
    // Plugin discovery is cheap (manifest scan) and must precede the key.
    let entry_path = std::path::Path::new(path);
    let mut timer = zz_run_cache::StageTimer::start();
    let plugin_funcs = zz_build::discover_plugin_manifests(entry_path);
    timer.stage("plugin discovery");
    if let Ok(slug) =
        zz_run_cache::run_key_with_features(entry_path, &plugin_funcs, embed.as_deref(), features)
    {
        timer.stage("run key");
        if let Some(hit) = zz_run_cache::lookup(&slug) {
            timer.stage("lookup");
            zz_run_cache::log_hit(&slug);
            // Cache hit: execute through VmBackend::run_chunks (unified path),
            // mirroring run_cached's setup (natives, plugins, pure-ZZ stdlib).
            let path = std::path::Path::new(path);
            let project_root = zz_loader::find_project_root(path).unwrap_or_else(|| {
                path.parent()
                    .unwrap_or(std::path::Path::new("."))
                    .to_path_buf()
            });
            enforce_project_zz(path)?;
            // Natives scoped to the recorded imports (== the miss path's loader
            // natives exactly): full-module registrations under default namespaces,
            // alias replays, selective bare names, and wildcard bare names.
            let mut natives = zz_stdlib::natives::stdlib_natives();
            {
                let mut funcs = std::collections::HashMap::new();
                for module in &hit.meta.stdlib_modules {
                    let ns = module.rsplit('.').next().unwrap_or(module);
                    let _ =
                        zz_stdlib::register_module_namespace(module, ns, &mut funcs, &mut natives);
                }
                for (module, ns) in &hit.meta.stdlib_aliases {
                    let short = module.strip_prefix("std.").unwrap_or(module);
                    let _ =
                        zz_stdlib::register_module_namespace(short, ns, &mut funcs, &mut natives);
                }
                for (module, items) in &hit.meta.stdlib_selectives {
                    let _ = zz_stdlib::register_selective_namespace(
                        module,
                        items,
                        &mut funcs,
                        &mut natives,
                    );
                }
                for module in &hit.meta.stdlib_wildcards {
                    let _ =
                        zz_stdlib::register_wildcard_namespace(module, &mut funcs, &mut natives);
                }
            }
            timer.stage("natives rebuild");
            // Load plugins into natives (same as setup_interp does).
            let first_try = match load_vm_plugins(&project_root, &mut natives, &plugin_funcs) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("zz: warning: {e}");
                    0
                }
            };
            if !plugin_funcs.is_empty() && first_try == 0 {
                zz_build::ensure_native_hooks(&project_root);
                if let Err(e) = load_vm_plugins(&project_root, &mut natives, &plugin_funcs) {
                    eprintln!("zz: warning: {e}");
                }
            }
            let mut interp = seed_interp(SeedInputs {
                natives,
                consts: hit.meta.consts.clone(),
                import_aliases: hit.meta.import_aliases.clone(),
                stdlib_aliases: hit.meta.stdlib_aliases.clone(),
                script_args: script_args.to_vec(),
                embed: embed.as_deref().map(|p| p.to_path_buf()),
                stdlib_modules: hit.meta.stdlib_modules.clone(),
            })
            .map_err(|e| e.to_string())?;
            timer.stage("interp seed");
            let chunks: Vec<Arc<zz_runtime::vm::Chunk>> = hit
                .modules
                .iter()
                .map(|bytes| {
                    let loaded = codec::decode(bytes).expect("valid .zzc");
                    verify::verify(&loaded).expect("valid .zzc");
                    raise::raise(&loaded).expect("valid .zzc")
                })
                .collect();
            match run_chunks(
                &mut interp,
                &chunks,
                path.to_str().unwrap_or(""),
                script_args,
                &[(path.to_string_lossy().into_owned(), String::new())],
            ) {
                Ok(code) => {
                    if code != 0 {
                        return Err(format!("program exited with code {code}"));
                    }
                    return Ok(());
                }
                // Stale or corrupt entry (e.g. toolchain drift the key
                // missed): fall through to the full pipeline, which
                // re-stores cleanly. Never fail a run on cache content.
                Err(e) => {
                    if std::env::var("ZZ_VERBOSE").is_ok() {
                        eprintln!("zz: run cache entry unusable ({e}), recompiling");
                    }
                }
            }
        } else {
            if zz_run_cache::cache_enabled() {
                zz_run_cache::log_miss(&slug);
            }
        }
        // Miss: full pipeline via the shared frontend + VM backend, then
        // store the compiled IR for next time.
        let obs = NoopObserver;
        let prog =
            compile_frontend_once(entry_path, path, features, &obs).map_err(|e| e.to_string())?;
        let vm = VmBackend;
        let artifact = vm.compile(&prog).map_err(|e| e.to_string())?;
        let code = vm
            .run(&prog, &artifact, script_args)
            .map_err(|e| e.to_string())?;
        if code != 0 {
            return Err(format!("program exited with code {code}"));
        }
        // Store compiled IR for next time (shared with the cache key path).
        let cached_modules = vm.compile(&prog).ok().and_then(|a| match a {
            zz_build::backend::Artifact::Vm(modules) => Some(modules),
            _ => None,
        });
        if let Some(modules) = cached_modules {
            // Build meta from prog fields the run cache needs.
            let meta = zz_run_cache::RunMeta {
                consts: prog.consts.clone(),
                import_aliases: prog.import_aliases.clone(),
                stdlib_aliases: prog.stdlib_aliases.clone(),
                stdlib_modules: prog.stdlib_modules.clone(),
                stdlib_selectives: prog.stdlib_selectives.clone(),
                stdlib_wildcards: prog.stdlib_wildcards.clone(),
            };
            zz_run_cache::store(&slug, &modules, &meta);
        }
        return Ok(());
    }

    // Key computation failed (unreadable entry): today's behavior exactly.
    let mut prep = prepare_run_with_features(path, script_args, embed, features)?;
    let mut last = Value::Unit;
    for (i, program) in prep.programs.iter().enumerate() {
        match prep.interp.run_typed_with_resolutions(
            program,
            prep.types.clone(),
            prep.symbol_map.clone(),
            prep.structs.clone(),
            prep.enums.clone(),
            prep.resolutions.clone(),
        ) {
            Ok(v) => last = v,
            Err(e) => {
                let (name, source) = prep
                    .files
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| (prep.entry_path.clone(), String::new()));
                return Err(render_eval_error(&e, &name, &source));
            }
        }
    }
    run_entry_main(
        &mut prep.interp,
        last,
        &prep.entry_path,
        script_args,
        &prep.files,
    )
}

/// `zz run --native [<file>]`: build (cached, published to the
/// authoritative output destination, `-o` overrides like `build`) and
/// execute. The file argument defaults to the project entry inside a
/// project.
fn run_native(
    path: Option<&String>,
    script_args: &[String],
    embed: Option<std::path::PathBuf>,
    output: Option<std::path::PathBuf>,
    features: &zz_pm::manifest::FeatureSelection,
) -> Result<(), String> {
    // Per-invocation compilation unit: transient allocations are reclaimed in
    // O(1) on drop (plan #1).
    let mut work = ScopedBump::new();
    let resolved = resolve_run_entry(
        path,
        "zz run --native [<file.zz>]",
        "provide the path to a .zz file to compile and execute",
    )?;
    let path: &str = work.alloc_str(resolved.as_str());
    let p = std::path::Path::new(path);
    // Fail fast on an unsatisfied `[package] zz` compiler requirement.
    enforce_project_zz(p)?;
    zz_loader::validate_feature_selection(p, features)?;
    // Release mode for true native speed — unless `ZZ_NATIVE_DEV=1`
    // (parity sweeps: `-O0 -g`, no LTO, ~4x faster clang per fixture;
    // same generated C, separate cache entries via the fingerprint).
    let mode = if std::env::var("ZZ_NATIVE_DEV").is_ok() {
        zz_build::BuildMode::Dev
    } else {
        zz_build::BuildMode::Release
    };
    let auto_output = output.is_none();
    let rel = zz_build::ReleaseOptions {
        embed,
        output,
        features: features.clone(),
        ..Default::default()
    };
    // Publish through a private destination when the user gave no `-o`:
    // parallel same-named runs (e.g. the parity suites) shared one
    // published binary, so a build could stage a sibling's program between
    // publish and stage — rotating VM-vs-native mismatches. An explicit
    // `-o` keeps today's shared destination (user's choice, user's race).
    // auto_tmp tracks the private dir for best-effort cleanup below.
    let mut auto_tmp: Option<std::path::PathBuf> = None;
    let rel = if auto_output {
        static RUN_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let uniq = RUN_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp = std::env::temp_dir().join(format!("zz-run-native-{}-{uniq}", std::process::id()));
        auto_tmp = Some(tmp.clone());
        zz_build::ReleaseOptions {
            output: Some(tmp.join("zz_out")),
            ..rel
        }
    } else {
        rel
    };
    // Publish through the normal destination, then execute a private
    // staged copy: concurrent same-named publishes can never swap the
    // binary mid-exec.
    let obs = zz_build::NoopObserver;
    let prog =
        zz_build::compile_frontend_once(p, path, features, &obs).map_err(|e| e.to_string())?;
    let backend = zz_build::backend::NativeBackend::new(mode, rel);
    let artifact = backend.compile(&prog).map_err(|e| e.to_string())?;
    let (bin, cleanup) = zz_build::stage_exec_copy(match &artifact {
        zz_build::backend::Artifact::Native(path) => path,
        _ => unreachable!("native backend produces a Native artifact"),
    })?;
    let code = match zz_build::exec_binary(&bin, script_args) {
        Ok(code) => code,
        Err(e) => {
            cleanup();
            return Err(e);
        }
    };
    cleanup();
    // Best-effort removal of the private publish dir (never the user's
    // explicit `-o`): `run` must not litter temp or CWD.
    if let Some(dir) = auto_tmp {
        let _ = std::fs::remove_dir_all(&dir);
    }
    if code != 0 {
        // Exit code 1 from generated code is the deliberate runtime-trap
        // path (`zz error: ...` already on stderr), not a crash. Only say
        // "panicked" for signal-ish codes it could actually mean.
        let hint = if code == 1 {
            "hint: the program stopped on a runtime error; see the `zz error:` line above"
        } else {
            "hint: the program may have crashed (signal or abort); re-run with `zz run` (VM) to compare behavior"
        };
        return Err(format!("native program exited with code {code}\n{hint}"));
    }
    Ok(())
}

/// `zz run [FLAGS] [<file>]`: the VM by default, the native backend with
/// `--native`. Flags and the run-cache engine switch were undiscoverable
/// from the subcommand (it answered `--help` with "missing file argument"),
/// so print them here (#509).
fn print_run_help() {
    println!(
        "\
usage: zz run [--native|--bytecode] [--watch] [--embed <dir>] [-o <name>] [--features <list>|--all-features] [<file.zz>]

type-check and run a ZZ source file through the VM (leaving no build
artifacts), or through the native backend with `--native`. Inside a
project the file defaults to the entry (`src/main.zz`, then `main.zz`).

ENGINES:
  (default)            VM: a warm run cache executes the cached IR in the chunk VM;
                       a cold one compiles to IR and executes the chunk VM.
  --bytecode           always compile to IR and execute the chunk VM; accepts a
                       `.zzc` file to load directly

  --native             build through the cached Clang pipeline and run the binary

FLAGS:
  --embed <dir>        expose a static asset directory (`fs.embedfs()`)
  -o, --output <name>  name the published binary (`--native` only)
  --watch              re-check and restart on save (VM runs only)
  --clear              clear the screen per restart (with `--watch`)
  --debounce <ms>      quiet time before a restart (default 150; with `--watch`)
  --watch-ignore <glob>  skip matching paths (repeatable; with `--watch`)
  --features <list>    enable project features (comma-separated; repeatable)
  --all-features       enable every declared [features] entry
  -h, --help           show this help

RUN CACHE:
  Warm runs decode the cached IR for the whole dependency closure and execute it
  in the chunk VM; cold runs compile to IR and execute the chunk VM, caching the
  IR they compile.
  Entries live under `~/.zz/cache/run-v2` (LRU, 256 entries); a miss, a corrupt
  entry or any toolchain change falls back to a full recompile.

ENVIRONMENT:
  ZZ_RUN_CACHE=0       disable the run cache (read and write) — this forces a
                       full recompile on every run.
  ZZ_VERBOSE=1         print run-cache hit/miss and stage lines

Arguments after the file are passed to the program. `zz cache clean` wipes the
global cache, run entries included."
    );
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
    // value never looks like a file, then thread into cache + loader.
    let (features, _build_args) = extract_feature_flags(args)?;

    // Training args for `--full -- <program args>`: everything after the
    // first `--` belongs to the training run, never to flag parsing —
    // so the split happens before any flag is read. A bare `--` still
    // triggers the PGO pipeline (training with no args is valid).
    let dashdash = args.iter().position(|a| a == "--");
    let (flag_args, train_args) = split_train_args(args);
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
        None => resolve_default_entry(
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
        chunk: flag_args
            .iter()
            .any(|a| a == "--chunk" || a == "--unstable-chunk")
            || std::env::var("ZZ_CHUNK_C").is_ok(),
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
    let obs = zz_build::NoopObserver;
    let prog =
        zz_build::compile_frontend_once(p, path, &features, &obs).map_err(|e| e.to_string())?;
    let backend = zz_build::backend::NativeBackend::new(mode, rel);
    let artifact = backend.compile(&prog).map_err(|e| e.to_string())?;
    let dest = match &artifact {
        zz_build::backend::Artifact::Native(path) => path.clone(),
        _ => unreachable!("native backend produces a Native artifact"),
    };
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
fn split_train_args(args: &[String]) -> (&[String], Vec<String>) {
    match args.iter().position(|a| a == "--") {
        Some(i) => (&args[..i], args.get(i + 1..).unwrap_or(&[]).to_vec()),
        None => (args, Vec::new()),
    }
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
        None => resolve_default_entry(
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

/// Value of a `--flag value` or `--flag=value` CLI flag.
fn parse_flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut iter = args.iter().peekable();
    while let Some(a) = iter.next() {
        if let Some(v) = a.strip_prefix(&format!("{flag}=")) {
            return Some(v.to_string());
        }
        if a == flag {
            if let Some(v) = iter.next() {
                return Some(v.clone());
            }
        }
    }
    None
}

/// Extract `--features <list>` (repeatable, comma-separated) and
/// `--all-features` from a subcommand's argv (#488). Returns the parsed
/// selection plus the remaining argv; the loader and the script must never
/// see the flags.
pub(crate) fn extract_feature_flags(
    args: &[String],
) -> Result<(zz_pm::manifest::FeatureSelection, Vec<String>), String> {
    let mut requested: Vec<String> = Vec::new();
    let mut all = false;
    let mut out: Vec<String> = Vec::with_capacity(args.len());
    // Everything after `--` belongs to the program being run/built (e.g.
    // `zz build -- ...` training args), never to zz's own flags.
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let (head, tail) = args.split_at(split);
    let mut i = 0;
    while i < head.len() {
        let a = &head[i];
        if a == "--all-features" {
            all = true;
            i += 1;
            continue;
        }
        if a == "--features" {
            let Some(value) = head.get(i + 1) else {
                return Err("`--features` needs a value\n\
                     hint: pass a comma-separated list, e.g. `--features locales-ar,extras`"
                    .to_string());
            };
            if value.trim().is_empty() {
                return Err("`--features` needs a value\n\
                     hint: pass a comma-separated list, e.g. `--features locales-ar,extras`"
                    .to_string());
            }
            requested.push(value.clone());
            i += 2;
            continue;
        }
        if let Some(value) = a.strip_prefix("--features=") {
            if value.trim().is_empty() {
                return Err("`--features` needs a value\n\
                     hint: pass a comma-separated list, e.g. `--features locales-ar,extras`"
                    .to_string());
            }
            requested.push(value.to_string());
            i += 1;
            continue;
        }
        out.push(a.clone());
        i += 1;
    }
    out.extend_from_slice(tail);
    let names = zz_pm::manifest::parse_feature_list(&requested);
    Ok((zz_pm::manifest::FeatureSelection::new(names, all), out))
}

/// Re-emit feature flags into a child argv (`zz run --watch` replay).
fn push_feature_flags(argv: &mut Vec<String>, features: &zz_pm::manifest::FeatureSelection) {
    if features.all {
        argv.push("--all-features".to_string());
    }
    let names = features.names();
    if !names.is_empty() {
        argv.push("--features".to_string());
        argv.push(names.join(","));
    }
}

/// Whether `run`'s help flag appears before the entry file.
///
/// `zz run --help` must describe the subcommand, but everything after the
/// file belongs to the program: `zz run main.zz --help` forwards `--help`
/// and must not be swallowed. Values of value-taking flags are skipped so
/// `zz run --embed assets --help` still reaches the help.
fn help_before_entry(args: &[String]) -> bool {
    const VALUE_FLAGS: [&str; 6] = [
        "--embed",
        "-o",
        "--output",
        "--debounce",
        "--watch-ignore",
        "--features",
    ];
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--help" || a == "-h" {
            return true;
        }
        if a.starts_with('-') {
            // `--flag=value` carries its value inline.
            if !a.contains('=') && VALUE_FLAGS.contains(&a.to_string().as_str()) {
                skip_next = true;
            }
            continue;
        }
        // First positional: the entry file. Everything after it is the
        // program's argument vector.
        return false;
    }
    false
}

/// Strip value-flags (`--embed <dir>` / `--embed=<dir>`) plus any bare
/// flags in `bare` from an arg list (for `run`: the loader and the script
/// must never see CLI-only flags).
fn strip_flag_value(args: &[String], flag: &str, bare: &str) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == flag {
            skip_next = true;
            continue;
        }
        if a.starts_with(&format!("{flag}=")) {
            continue;
        }
        if a == bare {
            continue;
        }
        out.push(a.clone());
    }
    out
}

/// Strip `-o <name>` / `--output <name>` (and `=` forms): `run --native`
/// consumes the output flag itself, so the script and the positional
/// file search must never see it or its value.
fn strip_output_flag(args: &[String]) -> Vec<String> {
    const FLAGS: [&str; 2] = ["-o", "--output"];
    let mut out = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if FLAGS.contains(&a.to_string().as_str()) {
            skip_next = true;
            continue;
        }
        if FLAGS.iter().any(|f| a.starts_with(&format!("{f}="))) {
            continue;
        }
        out.push(a.clone());
    }
    out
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

/// Parse, type-check, and optionally auto-fix files.
/// Check-time plugin validation (#238). Rendered as `zz check` errors so
/// drift and broken manifests fail at check time, never at `dlsym` time.
fn check_plugin_project(root: &std::path::Path) -> Result<(), String> {
    let zzi_path = root.join("plugin.zzi");
    let toml_path = root.join("zz.toml");

    // 1. Manifest headers + zzi grammar + C-ABI-safe types.
    let zzi = zz_plugin::load_manifest(&zzi_path).map_err(|e| {
        format!(
            "invalid plugin manifest `{}`: {e}\n\
             hint: fix `plugin.zzi` headers (`Version`/`C-ABI`/`Plugin-version`)\n\
                  and the `extern \"C\"` block",
            zzi_path.display()
        )
    })?;

    // 2. zz.toml [native.*] schema (sources exist, flags allowlisted, ...).
    let manifest = zz_pm::manifest::Manifest::load(&toml_path).map_err(|e| {
        format!(
            "invalid `zz.toml` for plugin `{}`: {e}\n\
             hint: add `[native.build-cc] sources = [...]` and `manifest = \"plugin.zzi\"`",
            root.display()
        )
    })?;
    if let Some(native) = &manifest.native {
        native
            .validate(root)
            .map_err(|e| format!("invalid `[native]` for plugin `{}`: {e}", root.display()))?;
    }

    // 3. Drift: zzi Plugin-version vs zz.toml package.version.
    if zzi.meta.plugin_version != manifest.package.version {
        return Err(format!(
            "version drift in plugin `{}`: plugin.zzi Plugin-version `{}` != zz.toml version `{}`\n\
                 hint: keep them in sync",
            root.display(),
            zzi.meta.plugin_version,
            manifest.package.version
        ));
    }

    // 4. Drift: every zzi symbol present in csrc/ (cheap textual check;
    //    `nm` verification stays at build time).
    let csrc_dir = root.join("csrc");
    let mut missing: Vec<String> = Vec::new();
    if csrc_dir.is_dir() {
        let sources: Vec<String> = std::fs::read_dir(&csrc_dir)
            .map_err(|e| format!("cannot read csrc/: {e}"))?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map(|ext| ext == "c").unwrap_or(false))
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
            .collect();
        for name in zzi.funcs.keys() {
            let leaf = name.rsplit('.').next().unwrap_or(name);
            if !sources.iter().any(|s| s.contains(leaf)) {
                missing.push(name.clone());
            }
        }
    } else if !zzi.funcs.is_empty() {
        missing = zzi.funcs.keys().cloned().collect();
    }
    if !missing.is_empty() {
        return Err(format!(
            "plugin `{}`: `plugin.zzi` symbols have no matching `csrc/*.c` definition: {}\n\
             hint: implement each declared native in `csrc/` (or remove it from `plugin.zzi`)",
            root.display(),
            missing.join(", ")
        ));
    }

    Ok(())
}

/// Normalized module identity: canonical when the path exists so an entry
/// named `./report.zz` and the same file imported as an absolute path agree.
fn normalized_module_name(module: &str) -> String {
    std::fs::canonicalize(module)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| module.to_string())
}

/// Do two diagnostic-owner names refer to the same source file?
fn same_source_path(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Identity of one diagnostic for cross-entry dedupe (#714).
///
/// Checking a directory type-checks each entry's whole import closure, so a
/// diagnostic inside a shared module is produced once per importer. Key by
/// owning module plus severity/span/message: the same warning re-surfaced by
/// a second entry is dropped, while equal messages from different modules or
/// spans are preserved.
#[derive(PartialEq, Eq, Hash)]
struct DiagKey {
    module: String,
    severity: zz_frontend::diag::Severity,
    span: Option<Span>,
    message: String,
}

/// Global (per-invocation) dedupe state for `zz check` (#714).
#[derive(Default)]
struct CheckDedupe {
    diags: std::collections::HashSet<DiagKey>,
    /// Modules that have already reported a root error (per-module dedup for
    /// `is_duplicate`/`first_failure`).
    #[allow(dead_code)]
    broken_modules: std::collections::HashSet<String>,
    /// Whether the "first module that broke" hint has already been printed
    /// this invocation, so it shows once globally instead of once per
    /// importing file (#711).
    first_hint_shown: bool,
    /// Memoized `module -> canonical name` (canonicalize is a syscall).
    names: std::collections::HashMap<String, String>,
}

impl CheckDedupe {
    fn key_module(&mut self, module: &str) -> String {
        if let Some(hit) = self.names.get(module) {
            return hit.clone();
        }
        let normalized = normalized_module_name(module);
        self.names.insert(module.to_string(), normalized.clone());
        normalized
    }

    /// Record a diagnostic. Returns `true` when it was already reported for
    /// this module (the caller must skip it).
    fn is_duplicate(&mut self, module: &str, diag: &zz_frontend::diag::RawDiag) -> bool {
        let module = self.key_module(module);
        !self.diags.insert(DiagKey {
            module,
            severity: diag.severity,
            span: diag.span,
            message: diag.message.clone(),
        })
    }

    /// Record a failing module. Returns `true` on the first failure seen for
    /// that module (callers print the root-cause line only then). Per-module
    /// dedup: each distinct module name gets one `true`.
    #[allow(dead_code)]
    fn first_failure(&mut self, module: &str) -> bool {
        let module = self.key_module(module);
        self.broken_modules.insert(module)
    }

    /// Returns `true` only on the first call this invocation: use this for
    /// the "first module that broke" root-cause hint so it prints once
    /// globally instead of once per importing file.
    fn first_hint(&mut self) -> bool {
        if self.first_hint_shown {
            return false;
        }
        self.first_hint_shown = true;
        true
    }
}

/// Merge per-module programs (dependency order) into one program for
/// whole-program analyses (HIR build, call graph, R2 checks).
fn merge_loaded_programs(programs: &[zz_frontend::ast::Program]) -> zz_frontend::ast::Program {
    zz_frontend::ast::Program {
        stmts: programs
            .iter()
            .flat_map(|p| p.stmts.iter().cloned())
            .collect(),
        span: programs
            .last()
            .map(|p| p.span)
            .unwrap_or_else(|| Span::new(0, 0)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn check_or_fix_path(
    path_arg: &Option<String>,
    do_fix: bool,
    interactive: bool,
    force: bool,
    show_stats: bool,
    format_json: bool,
    color_mode: ColorMode,
    features: &zz_pm::manifest::FeatureSelection,
    levels: LevelSet,
) -> Result<(), String> {
    use zz_frontend::diag::{FixSafety, Severity};

    let raw = path_arg.as_deref().unwrap_or(".");
    let base = std::path::PathBuf::from(raw);
    let files = zz_fmt::discover(&[base]).map_err(|e| format!("file discovery failed: {e}"))?;

    if files.is_empty() {
        return Err(format!("no .zz files found in `{raw}`"));
    }

    // Plugin DX (#238): check-time plugin validation. When the checked tree
    // contains a `plugin.zzi`, run the validation pass once and render its
    // diagnostics as check errors (drift, bad manifest, missing csrc
    // symbols, ...) — never a runtime `dlsym` surprise.
    let plugin_root = files.first().and_then(|p| {
        std::fs::canonicalize(p)
            .ok()
            .and_then(|c| zz_loader::find_project_root(&c))
    });
    if let Some(root) = &plugin_root {
        if root.join("plugin.zzi").exists() {
            if let Err(e) = check_plugin_project(root) {
                eprintln!("zz: {e}");
                return Err(e);
            }
        }
    }

    let mut total_errors = 0u32;
    let mut total_fixes = 0u32;
    let mut total_warnings = 0u32;
    let mut any_safe_fixits = false;
    let mut any_ambiguous = false;
    // --stats accumulators (#248).
    let mut stat_files = 0usize;
    let mut stat_modules = 0usize;
    let mut stat_hits = 0usize;
    let mut stat_misses = 0usize;
    let mut stat_seed = 0usize;
    let stats_start = std::time::Instant::now();
    // Machine-readable accumulation for `--format json` (#264): one
    // entry per checked file (empty diagnostics = clean).
    let mut json_files: Vec<(String, Vec<zz_frontend::diag::RawDiag>)> = Vec::new();
    // A directory check type-checks every entry's import closure, so a
    // diagnostic inside a shared module is produced once per importer.
    // Dedupe at the invocation level; `--fix` skips this so a real file's
    // own fixits are not lost when an earlier entry surfaced them first.
    let mut dedupe = CheckDedupe::default();

    for path in &files {
        // Per-file compilation unit: the file's source text (the largest
        // per-file allocation) lives in the bump and is reclaimed in O(1) on
        // drop, so checking many files keeps RSS flat instead of drifting
        // (plan #1). `path_str` is small and uses a normal String.
        let mut work = ScopedBump::new();
        let source: &mut str = work.alloc_str(
            std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?
                .as_str(),
        );
        let path_str = path.display().to_string();

        let file_start = std::time::Instant::now();
        zz_loader::validate_feature_selection(path, features)?;
        let loaded = zz_loader::load_program_check_with_features(path, features, levels.clone())?;
        let file_ms = file_start.elapsed().as_secs_f64() * 1000.0;
        if show_stats {
            stat_files += 1;
            stat_modules += loaded.stats.modules;
            stat_hits += loaded.stats.cache_hits;
            stat_misses += loaded.stats.cache_misses;
            stat_seed = stat_seed.max(loaded.stats.seed_funcs);
            eprintln!(
                "stats: {path_str}: {} modules ({} cached, {} checked), seed {} funcs, {file_ms:.1}ms",
                loaded.stats.modules,
                loaded.stats.cache_hits,
                loaded.stats.cache_misses,
                loaded.stats.seed_funcs,
            );
        }

        // Any error-severity diagnostic fails the check (#292). With
        // `--hard`, warnings also fail the check so CI can treat them as
        // errors. Compute this before cross-entry dedupe so a repeated
        // diagnostic still fails the run.
        let mut has_errors = loaded
            .errors
            .iter()
            .any(|e| e.diags.iter().any(|d| d.severity == Severity::Error));
        let file_warnings = if force {
            loaded
                .errors
                .iter()
                .filter(|e| e.diags.iter().any(|d| d.severity == Severity::Warning))
                .count()
        } else {
            0
        };
        total_warnings += file_warnings as u32;
        let mut loaded = loaded;
        if !do_fix {
            for e in &mut loaded.errors {
                let owner = e.name.clone();
                e.diags.retain(|d| !dedupe.is_duplicate(&owner, d));
            }
            loaded.errors.retain(|e| !e.diags.is_empty());
        }

        // D5 R2: plain globals reachable from a `task.spawn` closure must be
        // `state`. `zz run` already enforces this; mirror it here so `zz check`
        // reports the same Z0017 instead of silently passing racy globals.
        // Cheap textual prefilter: only programs that spawn tasks can have a
        // task-reachable global, so the extra HIR build stays rare.
        if !has_errors && !do_fix && source.contains("task.spawn") {
            let merged = merge_loaded_programs(&loaded.programs);
            let typed = zz_hir::build_program(
                &merged,
                std::collections::HashMap::new(),
                loaded.funcs.clone(),
                loaded.structs.clone(),
                loaded.aliases.clone(),
                loaded.enums.clone(),
                loaded.traits.clone(),
                loaded.trait_impls.clone(),
            );
            let cg = zz_hir::callgraph::build_callgraph(&typed.program);
            let mut r2_diags: Vec<zz_frontend::diag::RawDiag> = Vec::new();
            zz_hir::callgraph::check_r2_globals_vs_tasks(&typed.program, &cg, &mut r2_diags);
            if !r2_diags.is_empty() {
                has_errors = true;
                loaded.errors.push(zz_loader::LoadError {
                    name: path_str.clone(),
                    source: source.to_string(),
                    diags: r2_diags,
                });
            }
        }

        // Classify fixits by safety.
        let mut safe_fixits: Vec<zz_frontend::diag::FixIt> = Vec::new();
        let mut ambiguous_fixits: Vec<zz_frontend::diag::FixIt> = Vec::new();
        for e in &loaded.errors {
            // A dependency's spans index that dependency's source, never the
            // entry file's. Applying them to `new_source` below would edit
            // the wrong bytes, so `--fix <dir>` only fixes the file it is
            // currently writing.
            if !same_source_path(&e.name, &path_str) {
                continue;
            }
            for d in &e.diags {
                match d.severity {
                    Severity::Error | Severity::Warning => {
                        for fixit in &d.fixits {
                            match fixit.safety {
                                FixSafety::Safe => safe_fixits.push(fixit.clone()),
                                FixSafety::Ambiguous => ambiguous_fixits.push(fixit.clone()),
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if !do_fix {
            // Check-only mode: print diagnostics, track what's fixable.
            if format_json {
                let mut diags = Vec::new();
                for e in &loaded.errors {
                    diags.extend(e.diags.iter().cloned());
                }
                json_files.push((path_str.clone(), diags));
            } else {
                // Name the first module that broke before the cascade, so
                // the user sees the root cause instead of follow-on noise.
                if let Some(first) = loaded.errors.first() {
                    if dedupe.first_hint() {
                        eprintln!("first module that broke: {} ({})\n", first.name, path_str);
                    }
                }
                for e in &loaded.errors {
                    let mut files_ctx = Files::new();
                    let id = files_ctx.add(e.name.clone(), e.source.clone());
                    eprint!("{}", render_to_string(&files_ctx, id, &e.diags, color_mode));
                }
            }
            if !safe_fixits.is_empty() {
                any_safe_fixits = true;
            }
            if !ambiguous_fixits.is_empty() {
                any_ambiguous = true;
            }
            if has_errors {
                total_errors += 1;
            }
            continue;
        }

        // Fix mode: apply fixits iteratively, re-checking after each pass,
        // until no new fixits are produced (fixed-point). This prevents
        // interacting fixes (e.g. a rename that invalidates another fix's
        // target) from leaving dangling references (#3). Capped to avoid
        // infinite loops on pathological fixit interactions.
        let mut current_source: String = source.to_string();
        let mut fix_iteration = 0u32;
        const MAX_FIX_ITERATIONS: u32 = 5;

        loop {
            // Collect fixits from current loaded.errors.
            let mut safe_fixits: Vec<zz_frontend::diag::FixIt> = Vec::new();
            let mut ambiguous_fixits: Vec<zz_frontend::diag::FixIt> = Vec::new();
            for e in &loaded.errors {
                // A dependency's spans index that dependency's source, never the
                // entry file's. Applying them to `new_source` below would edit
                // the wrong bytes, so `--fix <dir>` only fixes the file it is
                // currently writing.
                if !same_source_path(&e.name, &path_str) {
                    continue;
                }
                for d in &e.diags {
                    match d.severity {
                        Severity::Error | Severity::Warning => {
                            for fixit in &d.fixits {
                                match fixit.safety {
                                    FixSafety::Safe => safe_fixits.push(fixit.clone()),
                                    FixSafety::Ambiguous => ambiguous_fixits.push(fixit.clone()),
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }

            let mut approved: Vec<zz_frontend::diag::FixIt> = safe_fixits;

            // Handle ambiguous fixes based on mode.
            if !ambiguous_fixits.is_empty() {
                if force {
                    // --hard: auto-apply all ambiguous fixes.
                    approved.extend(ambiguous_fixits);
                } else if interactive {
                    // -i / --interactive: prompt user for each ambiguous fix.
                    for fixit in &ambiguous_fixits {
                        let start = fixit.span.start as usize;
                        let end = fixit.span.end as usize;
                        if end > current_source.len() || start > end {
                            continue;
                        }
                        let original = &current_source[start..end];
                        let line_num = current_source[..start].matches('\n').count() + 1;

                        if fixit.alternatives.len() > 1 {
                            // Multiple candidates: show numbered menu.
                            eprintln!("  Ambiguous field `{original}` at {path_str}:{line_num}:");
                            for (i, alt) in fixit.alternatives.iter().enumerate() {
                                eprintln!("    [{}] {}", i + 1, alt);
                            }
                            eprintln!("    [s] Skip");
                            eprint!("  Choice [1-{}]: ", fixit.alternatives.len());

                            let mut input = String::new();
                            std::io::stdin()
                                .read_line(&mut input)
                                .map_err(|e| format!("stdin error: {e}"))?;
                            let trimmed = input.trim();

                            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("s") {
                                eprintln!("    skipped");
                                continue;
                            }

                            // Parse number.
                            match trimmed.parse::<usize>() {
                                Ok(n) if n >= 1 && n <= fixit.alternatives.len() => {
                                    let mut chosen_fixit = fixit.clone();
                                    chosen_fixit.replacement = fixit.alternatives[n - 1].clone();
                                    approved.push(chosen_fixit);
                                    eprintln!(
                                        "    applied: `{original}` → `{}`",
                                        fixit.alternatives[n - 1]
                                    );
                                }
                                _ => {
                                    eprintln!("    invalid choice, skipped");
                                }
                            }
                        } else {
                            // Single candidate: simple Y/n prompt.
                            eprint!(
                                "  ambiguous fix: `{original}` at {path_str}:{} — apply `{}`? [Y/n]: ",
                                fixit.span.start, fixit.replacement,
                            );
                            let mut input = String::new();
                            std::io::stdin()
                                .read_line(&mut input)
                                .map_err(|e| format!("stdin error: {e}"))?;
                            let trimmed = input.trim();
                            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("y") {
                                approved.push(fixit.clone());
                                eprintln!("    applied: `{original}` → `{}`", fixit.replacement);
                            } else {
                                eprintln!("    skipped");
                            }
                        }
                    }
                } else {
                    // Default --fix: skip ambiguous, hint user.
                    any_ambiguous = true;
                }
            }

            // Apply all approved fixits in one pass, right-to-left to avoid
            // offset shifts. Zero-width spans are insertions (`start == end`):
            // replacing an empty range inserts text.
            let mut applied = 0u32;
            if !approved.is_empty() {
                let mut new_source = current_source.clone();
                approved.sort_by_key(|b| std::cmp::Reverse(b.span.start));
                for fixit in &approved {
                    let start = fixit.span.start as usize;
                    let end = fixit.span.end as usize;
                    if end <= current_source.len() && start <= end {
                        let original = current_source[start..end].to_string();
                        new_source.replace_range(start..end, &fixit.replacement);
                        applied += 1;
                        let label = if fixit.safety == zz_frontend::diag::FixSafety::Safe {
                            if start == end {
                                "inserted"
                            } else {
                                "fixed"
                            }
                        } else {
                            "fixed (force)"
                        };
                        let (line, col) = line_col(&current_source, start);
                        eprintln!(
                            "  {label}: `{original}` → `{}` at {path_str}:{line}:{col}",
                            fixit.replacement,
                        );
                    }
                }

                if applied > 0 {
                    std::fs::write(path, &new_source)
                        .map_err(|e| format!("cannot write `{path_str}`: {e}"))?;
                    current_source = new_source.clone();
                    eprintln!("zz: applied {applied} fix(es) to `{path_str}`");
                    total_fixes += applied;
                }
            }

            if applied == 0 {
                break;
            }

            fix_iteration += 1;
            if fix_iteration >= MAX_FIX_ITERATIONS {
                eprintln!("zz: reached maximum fix iterations ({MAX_FIX_ITERATIONS}), stopping");
                break;
            }

            // Re-check the modified file to discover any new fixits produced
            // by the previous round (e.g. a rename that now leaves a dangling
            // reference which itself has a fixit).
            let reloaded =
                zz_loader::load_program_check_with_features(path, features, levels.clone())
                    .map_err(|e| format!("cannot re-check `{path_str}`: {e}"))?;
            loaded = reloaded;
        }
    }

    // Machine-readable report for `--format json` (#264): stdout
    // carries the full diagnostic set even when the exit code signals
    // failure (same contract as compiler JSON protocols).
    if format_json && !do_fix {
        #[derive(serde::Serialize)]
        struct CheckJsonDiag<'a> {
            #[serde(flatten)]
            diag: &'a zz_frontend::diag::RawDiag,
            kind: Option<&'static str>,
        }
        #[derive(serde::Serialize)]
        struct CheckJsonFile<'a> {
            file: &'a str,
            diagnostics: Vec<CheckJsonDiag<'a>>,
        }
        #[derive(serde::Serialize)]
        struct CheckJson<'a> {
            files: Vec<CheckJsonFile<'a>>,
        }
        let report = CheckJson {
            files: json_files
                .iter()
                .map(|(file, diagnostics)| CheckJsonFile {
                    file: file.as_str(),
                    diagnostics: diagnostics
                        .iter()
                        .map(|diag| CheckJsonDiag {
                            diag,
                            kind: diag.code.and_then(error_code_kind),
                        })
                        .collect(),
                })
                .collect(),
        };
        match serde_json::to_string(&report) {
            Ok(json) => println!("{json}"),
            Err(e) => return Err(format!("cannot encode diagnostics as JSON: {e}")),
        }
    }

    if !do_fix && (total_errors > 0 || (force && total_warnings > 0)) {
        return Err(format!(
            "{total_errors} file(s) failed type-check{}",
            if force && total_warnings > 0 {
                format!(" ({total_warnings} with warnings as errors via --hard)")
            } else {
                String::new()
            }
        ));
    }

    if do_fix && total_fixes == 0 {
        eprintln!("zz: no fixable diagnostics in `{raw}`");
    }

    // Footer hints in check-only mode.
    if !do_fix && (any_safe_fixits || any_ambiguous) {
        if any_safe_fixits {
            eprintln!("help: run `zz check --fix {raw}` to automatically apply safe fixes");
        }
        if any_ambiguous {
            eprintln!(
                "help: run `zz check --fix -i {raw}` to review ambiguous fixes interactively"
            );
            eprintln!("help: run `zz check --fix --hard {raw}` to force-apply all fixes");
        }
    }
    if show_stats {
        let total_ms = stats_start.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "stats: {stat_files} files, {stat_modules} modules ({} cached, {} checked), seed {stat_seed} funcs, {total_ms:.1}ms total",
            stat_hits, stat_misses,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::{check_or_fix_path, CheckDedupe, LevelSet};
    use zz_frontend::diag::{warning_at, ColorMode};
    use zz_frontend::span::Span;

    fn write_temp(src: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "zz_check_test_{}_{}.zz",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::write(&path, src).unwrap();
        path
    }

    /// Run `zz check` (check-only) under the isolated cache env: sharing the
    /// process-global cache env with the loader's cache-counting tests
    /// otherwise pollutes their entry counts mid-flight.
    fn check_isolated(path: &str, color_mode: ColorMode) -> Result<(), String> {
        zz_loader::cache::with_isolated_cache(|| {
            check_or_fix_path(
                &Some(path.to_string()),
                false,
                false,
                false,
                false,
                false,
                color_mode,
                &zz_pm::manifest::FeatureSelection::default(),
                LevelSet::default(),
            )
        })
    }

    /// Run `zz check --fix` (fix mode) under the isolated cache env.
    fn fix_isolated(path: &str, color_mode: ColorMode) -> Result<(), String> {
        zz_loader::cache::with_isolated_cache(|| {
            check_or_fix_path(
                &Some(path.to_string()),
                true,
                false,
                false,
                false,
                false,
                color_mode,
                &zz_pm::manifest::FeatureSelection::default(),
                LevelSet::default(),
            )
        })
    }

    #[test]
    fn check_dedupe_collapses_shared_module_warning() {
        // #714: a directory check re-checks every entry's closure; the same
        // warning from a shared module must be surfaced once.
        let diag = warning_at(
            "unused `Result` — errors are silently discarded",
            Span::new(10, 20),
        );
        let mut dedupe = CheckDedupe::default();
        assert!(!dedupe.is_duplicate("report.zz", &diag), "first sighting");
        assert!(dedupe.is_duplicate("report.zz", &diag), "second importer");
        // A different module or span is a different diagnostic.
        assert!(!dedupe.is_duplicate("other.zz", &diag));
        assert!(!dedupe.is_duplicate(
            "report.zz",
            &warning_at("another warning", Span::new(10, 20))
        ));
    }

    #[test]
    fn check_dedupe_reports_each_broken_module_once() {
        let mut dedupe = CheckDedupe::default();
        assert!(dedupe.first_failure("report.zz"));
        assert!(!dedupe.first_failure("report.zz"));
        assert!(dedupe.first_failure("walker.zz"));
    }

    #[test]
    fn fix_inserts_missing_match_comma() {
        // Zero-width insertion fixits must apply, not silently skip.
        let path = write_temp("match .ok(1) { .ok(n) => { n } .err(_) => { 0 } }\n");
        let result = fix_isolated(&path.to_string_lossy(), ColorMode::Auto);
        assert!(result.is_ok(), "expected fix ok, got {result:?}");
        let fixed = fs::read_to_string(&path).unwrap();
        assert!(fixed.contains(", .err"), "comma not inserted: {fixed:?}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn check_ok_on_valid_file() {
        let path = write_temp("x := 1 + 2\nprintln(x)\n");
        let result = check_isolated(&path.to_string_lossy(), ColorMode::Auto);
        assert!(result.is_ok(), "expected ok, got {result:?}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn check_ok_on_phase4_features() {
        let path = write_temp(
            "scores := [10, 20, 30]\ny := scores[1]\nz := scores[1:3]\nfunc dbl(a: int, b: int) -> int { return a * b }\nw := 5 |> dbl(3)\nt := typeof(w)\n",
        );
        let result = check_isolated(&path.to_string_lossy(), ColorMode::Auto);
        assert!(result.is_ok(), "expected ok, got {result:?}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn check_rejects_type_error() {
        let path = write_temp("x := 1 + \"a\"\n");
        let result = check_isolated(&path.to_string_lossy(), ColorMode::Auto);
        assert!(result.is_err(), "expected type error");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn check_rejects_index_error() {
        let path = write_temp("x := 5\nx[0]\n");
        let result = check_isolated(&path.to_string_lossy(), ColorMode::Auto);
        assert!(result.is_err(), "expected index type error");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn check_rejects_fixable_error() {
        // #292: an error carrying auto-fix suggestions (typo fixit) must
        // still fail `zz check` — only warnings exit 0.
        let path = write_temp("func main() {\n    count := 1\n    println(cout)\n}\n");
        let result = check_isolated(&path.to_string_lossy(), ColorMode::Auto);
        assert!(result.is_err(), "expected fixable typo error to fail check");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn check_ok_on_warnings_only() {
        // #292: warnings alone (unused variable) must stay exit 0.
        let path = write_temp("func main() {\n    unused_xyz := 1\n}\n");
        let result = check_isolated(&path.to_string_lossy(), ColorMode::Auto);
        assert!(
            result.is_ok(),
            "expected warnings-only to pass, got {result:?}"
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn check_missing_file_errors() {
        let result = check_isolated("/tmp/zz_no_such_file_zz.zz", ColorMode::Auto);
        assert!(result.is_err(), "expected error for missing file");
    }
    #[test]
    fn check_400_fn_file_stays_fast() {
        // Perf smoke guard (#248): 400 single-function definitions must
        // check in seconds, not minutes. The bound is deliberately generous
        // (100x the measured ~0.06s) — it catches catastrophic slowdowns
        // (e.g. quadratic seed handling), not 20% wobbles.
        let mut src = String::new();
        for i in 0..400 {
            src.push_str(&format!(
                "func zz_perf_fn_{i}(x: int) -> int {{ return x + {i} }}\n"
            ));
        }
        src.push_str("func main() {\n    println(zz_perf_fn_0(1))\n}\n");
        let path = write_temp(&src);
        let start = std::time::Instant::now();
        let result = check_isolated(&path.to_string_lossy(), ColorMode::Auto);
        let elapsed = start.elapsed();
        let _ = fs::remove_file(&path);
        assert!(result.is_ok(), "expected ok, got {result:?}");
        assert!(
            elapsed.as_secs() < 10,
            "400-fn check took {elapsed:?}, expected < 10s"
        );
    }
    #[test]
    fn check_no_arg_errors() {
        // NOTE: `examples/` is gitignored (personal scratch dir, absent in
        // CI checkouts) — scan a bounded subset of fixtures instead of all
        // 365 (~318MB source). Checking every fixture populates unbounded
        // process-global memory caches (MEM_CACHE + PARSED_PROGRAMS) that
        // persist across all 283 bin tests in one libtest process and can
        // OOM-kill the test runner. A subset still proves directory
        // discovery finds files and does not panic/IO-error.
        let fixtures_dir =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        assert!(fixtures_dir.is_dir(), "tests/fixtures dir should exist");
        let subset: Vec<&str> = vec![
            "stdlib/declarations.zz",
            "stdlib/net_tcp_test.zz",
            "stdlib/net_unix_test.zz",
            "stdlib/http_keepalive_p1.zz",
            "syntax/declarations.zz",
            "types/declarations.zz",
        ];
        let mut any_ok_or_type_error = false;
        for rel in &subset {
            let path = fixtures_dir.join(rel);
            if !path.is_file() {
                continue;
            }
            let result = check_isolated(&path.display().to_string(), ColorMode::Auto);
            match &result {
                Err(msg) if msg.contains("does not exist") || msg.contains("no .zz files") => {
                    panic!("scan should find files: {msg}");
                }
                _ => any_ok_or_type_error = true, // either Ok or type-check errors — both prove scanning worked.
            }
        }
        assert!(
            any_ok_or_type_error,
            "no fixture files were checked; directory discovery may be broken"
        );
        // Clear memory caches so RSS stays flat for the rest of the suite.
        zz_loader::cache::clear_all_caches_for_test();
    }
}

#[cfg(test)]
mod profile_tests {
    use super::split_train_args;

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

#[cfg(test)]
mod plugin_tests {
    use super::*;

    fn plugin_root() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write_zzi(root: &std::path::Path, content: &str) {
        std::fs::write(root.join("plugin.zzi"), content).unwrap();
    }

    fn write_toml(root: &std::path::Path, content: &str) {
        std::fs::write(root.join("zz.toml"), content).unwrap();
    }

    fn valid_zzi() -> String {
        "// Version: 1\n// C-ABI: 1\n// Plugin-version: 0.1.0\n\nextern \"C\" {\n    func ping() -> int\n}\n".to_string()
    }

    #[test]
    fn check_plugin_project_valid_passes() {
        let root = plugin_root();
        write_zzi(root.path(), &valid_zzi());
        write_toml(
            root.path(),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\n\n[native.build-cc]\nsources = [\"csrc/p.c\"]\nmanifest = \"plugin.zzi\"\n",
        );
        std::fs::create_dir_all(root.path().join("csrc")).unwrap();
        std::fs::write(
            root.path().join("csrc").join("p.c"),
            "const unsigned int ZZ_C_PLUGIN_ABI_VERSION = 1;\nint ping() { return 0; }\n",
        )
        .unwrap();
        assert!(check_plugin_project(root.path()).is_ok());
    }

    #[test]
    fn check_plugin_project_version_drift() {
        let root = plugin_root();
        write_zzi(
            root.path(),
            "// Version: 1\n// C-ABI: 1\n// Plugin-version: 9.9.9\n\nextern \"C\" {\n    func ping() -> int\n}\n",
        );
        write_toml(
            root.path(),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\n\n[native.build-cc]\nsources = [\"csrc/p.c\"]\nmanifest = \"plugin.zzi\"\n",
        );
        std::fs::create_dir_all(root.path().join("csrc")).unwrap();
        std::fs::write(
            root.path().join("csrc").join("p.c"),
            "int ping() { return 0; }\n",
        )
        .unwrap();
        let err = check_plugin_project(root.path()).unwrap_err();
        assert!(
            err.contains("version drift") && err.contains("9.9.9"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn check_plugin_project_missing_csrc_symbol() {
        let root = plugin_root();
        write_zzi(
            root.path(),
            "// Version: 1\n// C-ABI: 1\n// Plugin-version: 0.1.0\n\nextern \"C\" {\n    func ping() -> int\n    func absent() -> int\n}\n",
        );
        write_toml(
            root.path(),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\n\n[native.build-cc]\nsources = [\"csrc/p.c\"]\nmanifest = \"plugin.zzi\"\n",
        );
        std::fs::create_dir_all(root.path().join("csrc")).unwrap();
        // only `ping` defined; `absent` missing.
        std::fs::write(
            root.path().join("csrc").join("p.c"),
            "int ping() { return 0; }\n",
        )
        .unwrap();
        let err = check_plugin_project(root.path()).unwrap_err();
        assert!(err.contains("absent"), "unexpected: {err}");
        assert!(!err.contains("ping"), "ping should not be reported: {err}");
    }

    #[test]
    fn check_plugin_project_missing_zzi() {
        let root = plugin_root();
        write_toml(
            root.path(),
            "[package]\nname = \"p\"\nversion = \"0.1.0\"\n",
        );
        let err = check_plugin_project(root.path()).unwrap_err();
        assert!(err.contains("plugin.zzi"), "unexpected: {err}");
    }
}
