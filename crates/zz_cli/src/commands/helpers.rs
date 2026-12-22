//! Shared CLI helpers extracted from `main.rs` during the Phase D monolith split.
//! These are pure parsing / help / resolution utilities with no command logic.

use std::env;
use std::fs;

use zz_build::resolve_entry;
use zz_frontend::diag::{error_at, render_to_string, ColorMode as DiagColorMode, Files};
use zz_loader::find_project_root;
use zz_pm::manifest::{parse_feature_list, FeatureSelection};
use zz_runtime::EvalError;

/// Top-level usage text printed by `zz --help` and by the unknown-command arm.
pub(crate) const USAGE: &str = "\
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
    zz add bar --git URL --rev main   git dependency
    zz add baz --path ../baz          path dependency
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

/// Split args into flags (--flag items) and path (last non-flag arg).
/// Flags must precede the path: `zz check --fix src/`.
/// Short aliases are normalized per command: `-i` → `--interactive`,
/// `-f` → `--fix`. `-c` is a `fmt`-only alias for `--check` and is kept
/// verbatim here so other commands can reject it with a helpful error.
pub(crate) fn parse_path_and_flags(args: &[String]) -> (Option<String>, Vec<String>) {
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
pub(crate) fn wants_help(args: &[String]) -> bool {
    args.iter().any(|a| a == "--help" || a == "-h")
}

/// Extract `--color`/`--color=<value>` from args, returning the resolved
/// `ColorMode` together with the remaining args (color entries removed).
/// Shared by `check` and `fix` so the flag is parsed in one place (#D4).
pub(crate) fn extract_color_flag(args: &[String]) -> Result<(DiagColorMode, Vec<String>), String> {
    let mut color_mode = DiagColorMode::Auto;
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
                "auto" => DiagColorMode::Auto,
                "always" => DiagColorMode::Always,
                "never" => DiagColorMode::Never,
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
                "auto" => DiagColorMode::Auto,
                "always" => DiagColorMode::Always,
                "never" => DiagColorMode::Never,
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
pub(crate) fn print_subcommand_help(cmd: &str) {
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
  --warn-dead-suppression  warn when @lint(allow = ...) suppresses nothing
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

/// Convert a byte offset into a 1-based `(line, column)` pair.
///
/// The fix report used to print the raw byte offset where a line number was
/// expected (`two.zz:56` for an 8-line file), which is misleading when
/// reviewing what a fix changed (#586).
pub(crate) fn line_col(source: &str, offset: usize) -> (usize, usize) {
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

/// Resolve the entry file for `run` / `run --native` / `build` when the
/// file argument is omitted: the conventional project entry (`src/main.zz`,
/// then `main.zz`) under the project discovered from the current working
/// directory. An explicit argument is returned unchanged (its owning
/// project — resolved from the source path itself — decides the output
/// destination; see [`zz_build::planned_dest_for`]).
pub(crate) fn resolve_default_entry(usage: &str, hint: &str) -> Result<String, String> {
    let cwd = env::current_dir().map_err(|e| format!("cannot get cwd: {e}"))?;
    let Some(root) = find_project_root(&cwd) else {
        return Err(format!(
            "missing file argument\n\nusage: {usage}\nhint: {hint}"
        ));
    };
    // resolve_entry carries actionable hints for every failure shape.
    Ok(resolve_entry(&root)?.to_string_lossy().into_owned())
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

/// Value of a `--flag value` or `--flag=value` CLI flag.
pub(crate) fn parse_flag_value(args: &[String], flag: &str) -> Option<String> {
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
) -> Result<(FeatureSelection, Vec<String>), String> {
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
    let names = parse_feature_list(&requested);
    Ok((FeatureSelection::new(names, all), out))
}

/// Re-emit feature flags into a child argv (`zz run --watch` replay).
pub(crate) fn push_feature_flags(argv: &mut Vec<String>, features: &FeatureSelection) {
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
pub(crate) fn help_before_entry(args: &[String]) -> bool {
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
pub(crate) fn strip_flag_value(args: &[String], flag: &str, bare: &str) -> Vec<String> {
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
pub(crate) fn strip_output_flag(args: &[String]) -> Vec<String> {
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

/// Split training args at `--`: everything before is zz's flags, everything
/// after belongs to the program (e.g. `zz build -- ...` training args).
pub(crate) fn split_train_args(args: &[String]) -> (&[String], Vec<String>) {
    match args.iter().position(|a| a == "--") {
        Some(i) => (&args[..i], args.get(i + 1..).unwrap_or(&[]).to_vec()),
        None => (args, Vec::new()),
    }
}

/// Normalized module identity: canonical when the path exists so an entry
/// named `./report.zz` and the same file imported as an absolute path agree.
pub(crate) fn normalized_module_name(module: &str) -> String {
    fs::canonicalize(module)
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| module.to_string())
}

/// Do two diagnostic-owner names refer to the same source file?
pub(crate) fn same_source_path(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Render an eval error into a formatted diagnostic string.
pub(crate) fn render_eval_error(e: &EvalError, name: &str, source: &str) -> String {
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
        render_to_string(&files, id, &diags, DiagColorMode::Auto)
    }
}
