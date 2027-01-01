//! Phase D: `run` command group extracted from `main.rs`.
//!
//! Contains `run_cmd` (the dispatch entry) plus all run-specific helpers:
//! `prepare_run`, `prepare_run_with_features`, `prewarm_run_cache`,
//! `run_entry_main`, `run_file`, `run_bytecode`, `run_native`,
//! `print_run_help`, and the `PreparedRun` type.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use zz_arena::ScopedBump;
use zz_build::backend::{
    compile_frontend_for_aot, compile_frontend_once, frontend_source_fingerprint, run_chunks,
    seed_interp, Backend, SeedInputs, VmBackend,
};
use zz_build::{stage_exec_copy, BuildMode, NoopObserver, ReleaseOptions};
use zz_checker::SpanKey;
use zz_frontend::diag::{render_to_string, ColorMode as FrontendColorMode, Files};
use zz_frontend::span::Span;
use zz_hir::callgraph;
use zz_loader::find_project_root;
use zz_pm::manifest::FeatureSelection;
use zz_run_cache::{
    cache_enabled, log_hit, log_miss, lookup, run_key_with_features, store, RunMeta, StageTimer,
};
use zz_runtime::{Interp, Value};
use zz_stdlib::{
    natives::stdlib_natives, register_module_namespace, register_selective_namespace,
    register_wildcard_namespace, STDLIB_MODULES,
};
use zz_test_runner::{enforce_project_zz, load_vm_plugins};

use super::helpers::{render_eval_error, resolve_run_entry};

/// A `.zz` program ready to execute: loaded modules, HIR types, and a
/// fully seeded interpreter (natives, consts, pure-ZZ stdlib, aliases).
pub(crate) struct PreparedRun {
    pub(crate) interp: Interp,
    pub(crate) programs: Vec<zz_frontend::ast::Program>,
    pub(crate) files: Vec<(String, String)>,
    pub(crate) types: std::sync::Arc<std::collections::HashMap<SpanKey, zz_checker::Type>>,
    /// Function name → interned `Symbol` id, used by the VM compiler to
    /// resolve expression span types (e.g. enum construction). Built by the
    /// checker that produced `types`; the two maps share symbol ids.
    pub(crate) symbol_map: HashMap<String, u32>,
    pub(crate) structs: HashMap<String, zz_checker::StructSig>,
    pub(crate) enums: HashMap<String, zz_checker::EnumSig>,
    /// Checker per-node resolutions from the merge check, threaded to the VM
    /// compiler and `run_typed`.
    pub(crate) resolutions: std::sync::Arc<zz_checker::Resolutions>,
    /// func name → interned Symbol id, so `Compiler::type_of` can resolve a
    /// call's span to its resolved type (drives `sqlz.query` struct mapping
    /// and any other type-at-span lookups during VM execution).
    pub(crate) funcs: HashMap<String, zz_checker::FuncSig>,
    pub(crate) entry_path: String,
    /// Threaded out for the run cache: interpreter inputs that cannot be
    /// derived from `.zzc` bytes (stored in `meta.json` on a miss).
    consts: HashMap<String, f64>,
    import_aliases: HashMap<String, String>,
    stdlib_aliases: Vec<(String, String)>,
    /// Scoped-stdlib inputs: every stdlib module imported anywhere in the
    /// closure (any import kind) + selective/wildcard replays for bare-name
    /// natives. Hits execute only these modules' pure-ZZ programs.
    stdlib_modules: Vec<String>,
    stdlib_selectives: zz_loader::StdlibSelectives,
    stdlib_wildcards: Vec<String>,
}

/// `zz run [FLAGS] [<file>]` dispatch entry.
///
/// Routes to the VM, bytecode, native, watch, or daemon path based on
/// flags. Mirrors the former `Some("run")` arm of `main_inner`.
pub(crate) fn run_cmd(rest: &[String]) -> ExitCode {
    if super::helpers::help_before_entry(rest) {
        print_run_help();
        return ExitCode::SUCCESS;
    }
    // Feature-gated dependencies (#488): strip the flags before
    // file/arg parsing, then thread the selection through every
    // run path (VM, bytecode, native, watch, cache key).
    let (features, run_args) = match super::helpers::extract_feature_flags(rest) {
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

    let embed = super::helpers::parse_flag_value(rest, "--embed").map(PathBuf::from);
    // `-o` / `--output` names the published binary, `--native`
    // only: VM runs forward everything after the file to the
    // script untouched.
    let output = if native {
        super::helpers::parse_flag_value(rest, "--output")
            .or_else(|| super::helpers::parse_flag_value(rest, "-o"))
            .map(PathBuf::from)
    } else {
        None
    };
    // Strip `--embed <dir>` / `--embed=<dir>` (and `--native` /
    // `--bytecode`, plus `-o <name>` for native) so neither the
    // loader nor the script sees them as paths/args.
    let mut args: Vec<String> = super::helpers::strip_flag_value(rest, "--embed", "--native");
    args.retain(|a| a != "--bytecode" && a != "--explain-inference");
    if native {
        args = super::helpers::strip_output_flag(&args);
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
        // re-pay the .zzc round trip on every restart.
        if native || bytecode {
            eprintln!("zz: `--watch` supports VM runs only, not `--native` / `--bytecode`");
            return ExitCode::FAILURE;
        }
        let (flags, child_rest) = match crate::watch::parse_watch_flags(&args) {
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
        super::helpers::push_feature_flags(&mut child_argv, &features);
        match crate::watch::run_watch(resolved, child_argv, embed, flags) {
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
            let p = Path::new(&resolved);
            let mode = if std::env::var("ZZ_NATIVE_DEV").is_ok() {
                BuildMode::Dev
            } else {
                BuildMode::Release
            };
            match crate::daemon::daemon_build(p, mode) {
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

/// Seed an interpreter: native dispatch, math constants, pure-ZZ
/// stdlib programs, and import-alias mirrors. Shared by `run` and the
/// `.zzc` loader (which supplies stdlib natives and empty maps).
#[allow(clippy::too_many_arguments)]
fn setup_interp(
    natives: HashMap<String, zz_runtime::NativeEntry>,
    loaded_consts: &HashMap<String, f64>,
    import_aliases: HashMap<String, String>,
    stdlib_aliases: &[(String, String)],
    project_root: &Path,
    plugin_funcs: &[(String, zz_checker::FuncSig)],
    script_args: &[String],
    embed: Option<&Path>,
    mut timer: Option<&mut StageTimer>,
    // Scoped pure-ZZ stdlib: loader-module namespaces to execute
    // (`None` = all, for the `.zzc` loader which lacks import info).
    // Unimported stdlib code is unreachable by checked programs; the
    // runtime dependency closure comes from
    // `zz_stdlib::stdlib_program_closure`.
    stdlib_filter: Option<&[String]>,
) -> Result<Interp, String> {
    let mut natives = natives;
    let first_try = match load_vm_plugins(project_root, &mut natives, plugin_funcs) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("zz: warning: {e}");
            0
        }
    };
    if !plugin_funcs.is_empty() && first_try == 0 {
        zz_build::ensure_native_hooks(project_root);
        if let Err(e) = load_vm_plugins(project_root, &mut natives, plugin_funcs) {
            eprintln!("zz: warning: {e}");
        }
    }

    if let Some(t) = timer.as_mut() {
        t.stage("vm plugins");
    }

    // Delegate interpreter setup to zz_build::seed_interp so the cold path
    // (VmBackend::run) and warm path (run_file cache hit) share identical
    // interpreter seeding logic. setup_interp only owns plugin loading,
    // which lives in zz_test_runner and cannot move into zz_build.
    let inputs = SeedInputs {
        natives,
        consts: loaded_consts.clone(),
        import_aliases,
        stdlib_aliases: stdlib_aliases.to_vec(),
        script_args: script_args.to_vec(),
        embed: embed.map(|p| p.to_path_buf()),
        stdlib_modules: stdlib_filter.map(|m| m.to_vec()),
    };
    seed_interp(inputs).map_err(|e| e.to_string())
}

/// Load, check, and seed a `.zz` program for execution.
pub(crate) fn prepare_run(
    path: &str,
    script_args: &[String],
    embed: Option<PathBuf>,
) -> Result<PreparedRun, String> {
    prepare_run_with_features(path, script_args, embed, &FeatureSelection::default())
}

/// [`prepare_run`] with an explicit feature selection (#488).
pub(crate) fn prepare_run_with_features(
    path: &str,
    script_args: &[String],
    embed: Option<PathBuf>,
    features: &FeatureSelection,
) -> Result<PreparedRun, String> {
    let script_path = Path::new(path);
    // Project root: walk up from the script (entry files usually live in
    // `src/`; `zz.lock` sits at the root). Falls back to the script dir.
    let project_root = find_project_root(script_path)
        .unwrap_or_else(|| script_path.parent().unwrap_or(Path::new(".")).to_path_buf());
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
            render_to_string(&files, id, &e.diags, FrontendColorMode::Auto)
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
        HashMap::new(),
        funcs,
        _loaded_structs,
        aliases,
        _loaded_enums,
        _loaded_traits.clone(),
        _loaded_trait_impls.clone(),
    );
    // D5 R2: plain globals reachable from task.spawn must be `state`.
    let cg = callgraph::build_callgraph(&typed.program);
    let mut r2_errors: Vec<zz_frontend::diag::RawDiag> = Vec::new();
    callgraph::check_r2_globals_vs_tasks(&typed.program, &cg, &mut r2_errors);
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
    let native_names: Arc<HashSet<String>> =
        Arc::new(prep.interp.natives.keys().cloned().collect());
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
fn meta_from_prep(prep: &PreparedRun) -> RunMeta {
    RunMeta {
        consts: prep.consts.clone(),
        import_aliases: prep.import_aliases.clone(),
        stdlib_aliases: prep.stdlib_aliases.clone(),
        stdlib_modules: prep.stdlib_modules.clone(),
        stdlib_selectives: prep.stdlib_selectives.clone(),
        stdlib_wildcards: prep.stdlib_wildcards.clone(),
        source_digest: None,
    }
}

/// Pre-compile the project entry into the run cache (install-time
/// prewarming, cargo-style): after this, the first `zz run` hits instead
/// of paying parse+check+compile — even-cold runs go warm speed.
/// Best-effort: lookup hits and disabled caches return silently; one line
/// prints only when compilation actually happened. Never runs user code
/// (`prepare_run` loads, checks and seeds — execution stays in `run`).
/// Never fails: any error means `zz run` will surface it properly there.
pub(crate) fn prewarm_run_cache(root: &Path, features: &FeatureSelection) {
    if !cache_enabled() {
        return;
    }
    let entry = match zz_build::resolve_entry(root) {
        Ok(p) => p,
        Err(_) => return, // no entry (lib-only package): nothing to warm
    };
    let plugin_funcs = zz_build::discover_plugin_manifests(&entry);
    let slug = match run_key_with_features(&entry, &plugin_funcs, None, features) {
        Ok(s) => s,
        Err(_) => return,
    };
    if lookup(&slug).is_some() {
        return;
    }
    let path = entry.to_string_lossy().into_owned();
    let prep = match prepare_run_with_features(&path, &[], None, features) {
        Ok(p) => p,
        Err(_) => return, // check errors: `zz run` reports them
    };
    if let Some(modules) = compile_prep(&prep) {
        store(&slug, &modules, &meta_from_prep(&prep));
        println!("pre-compiled entry cache for instant runs");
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
    let entry_ns = Path::new(entry_path)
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
            vec![Value::Array(Arc::new(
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
    embed: Option<PathBuf>,
    features: &FeatureSelection,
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
    embed: Option<PathBuf>,
    features: &FeatureSelection,
) -> Result<(), String> {
    let mut prep = prepare_run_with_features(path, script_args, embed, features)?;
    let mut last = Value::Unit;
    for (i, program) in prep.programs.iter().enumerate() {
        let native_names: Arc<HashSet<String>> =
            Arc::new(prep.interp.natives.keys().cloned().collect());
        let chunk = Arc::new(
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
    let project_root = Path::new(path)
        .parent()
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let mut natives = stdlib_natives();
    {
        let mut funcs = HashMap::new();
        for module in STDLIB_MODULES {
            let ns = module.rsplit('.').next().unwrap_or(module);
            let _ = register_module_namespace(module, ns, &mut funcs, &mut natives);
        }
    }
    let empty_map = HashMap::new();
    let mut interp = setup_interp(
        natives,
        &empty_map,
        HashMap::new(),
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

/// `zz run [<file.zz>]`: the VM by default, the native backend with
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

/// `zz run [<file.zz>]`: VM execution path.
fn run_file(
    path: Option<&String>,
    script_args: &[String],
    embed: Option<PathBuf>,
    features: &FeatureSelection,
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
    zz_loader::validate_feature_selection(Path::new(path), features)?;

    // One-time-compiler fast path: the key is content-addressed over the
    // whole closure, so a hit executes cached IR with no frontend work.
    // Plugin discovery is cheap (manifest scan) and must precede the key.
    let entry_path = Path::new(path);
    let mut timer = StageTimer::start();
    let plugin_funcs = zz_build::discover_plugin_manifests(entry_path);
    timer.stage("plugin discovery");
    if let Ok(slug) = run_key_with_features(entry_path, &plugin_funcs, embed.as_deref(), features) {
        timer.stage("run key");
        if let Some(hit) = lookup(&slug) {
            timer.stage("lookup");
            log_hit(&slug);
            // Cache hit: execute through VmBackend::run_chunks (unified path),
            // mirroring run_cached's setup (natives, plugins, pure-ZZ stdlib).
            let path = Path::new(path);
            let project_root = find_project_root(path)
                .unwrap_or_else(|| path.parent().unwrap_or(Path::new(".")).to_path_buf());
            enforce_project_zz(path)?;
            // Natives scoped to the recorded imports (== the miss path's loader
            // natives exactly): full-module registrations under default namespaces,
            // alias replays, selective bare names, and wildcard bare names.
            let mut natives = stdlib_natives();
            {
                let mut funcs = HashMap::new();
                for module in &hit.meta.stdlib_modules {
                    let ns = module.rsplit('.').next().unwrap_or(module);
                    let _ = register_module_namespace(module, ns, &mut funcs, &mut natives);
                }
                for (module, ns) in &hit.meta.stdlib_aliases {
                    let short = module.strip_prefix("std.").unwrap_or(module);
                    let _ = register_module_namespace(short, ns, &mut funcs, &mut natives);
                }
                for (module, items) in &hit.meta.stdlib_selectives {
                    let _ = register_selective_namespace(module, items, &mut funcs, &mut natives);
                }
                for module in &hit.meta.stdlib_wildcards {
                    let _ = register_wildcard_namespace(module, &mut funcs, &mut natives);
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
                stdlib_modules: Some(hit.meta.stdlib_modules.clone()),
            })
            .map_err(|e| e.to_string())?;
            timer.stage("interp seed");
            let chunks: Vec<Arc<zz_runtime::vm::Chunk>> = hit
                .modules
                .iter()
                .map(|bytes| {
                    let loaded = zz_ir::codec::decode(bytes).expect("valid .zzc");
                    zz_ir::verify::verify(&loaded).expect("valid .zzc");
                    zz_ir::raise::raise(&loaded).expect("valid .zzc")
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
            if cache_enabled() {
                log_miss(&slug);
            }
        }
        // Fail fast on an unsatisfied `[package] zz` compiler requirement
        // before compiling from scratch on a cache miss (the hit path
        // already enforces this above).
        enforce_project_zz(entry_path)?;
        // Miss: full pipeline via the shared frontend + VM backend, then
        // store the compiled IR for next time.
        let obs = NoopObserver;
        let entry_ns = Path::new(path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut prog = compile_frontend_once(entry_path, &entry_ns, features, &obs)
            .map_err(|e| e.to_string())?;
        // Register plugin natives (from .so files loaded via dlsym) so the
        // VM can call plugin functions. The AOT path links them via the
        // native runtime archive; the VM path resolves them at runtime.
        let project_root = find_project_root(entry_path)
            .unwrap_or_else(|| entry_path.parent().unwrap_or(Path::new(".")).to_path_buf());
        let _ = zz_test_runner::load_vm_plugins(&project_root, &mut prog.natives, &plugin_funcs);
        let vm = VmBackend;
        // `vm.compile` lowers VM ops to IR for caching. VM-only ops such as
        // `VecInsert` have no IR twin (zz_ir/src/lower.rs) and fail here, but
        // `vm.run` below uses the chunk VM directly and handles them, so a
        // compile failure only means we cannot cache — not that we cannot run.
        let artifact = match vm.compile(&prog) {
            Ok(a) => a,
            Err(_) => zz_build::backend::Artifact::Vm(vec![]),
        };
        let code = vm
            .run(&prog, &artifact, script_args, embed.as_deref())
            .map_err(|e| e.to_string())?;
        if code != 0 {
            return Err(format!("program exited with code {code}"));
        }
        // Store compiled IR for next time (shared with the cache key path).
        // Only cache when compilation succeeded (skips VM-only-op programs).
        if let zz_build::backend::Artifact::Vm(modules) = &artifact {
            if !modules.is_empty() {
                let meta = RunMeta {
                    consts: prog.consts.clone(),
                    import_aliases: prog.import_aliases.clone(),
                    stdlib_aliases: prog.stdlib_aliases.clone(),
                    stdlib_modules: prog.stdlib_modules.clone(),
                    stdlib_selectives: prog.stdlib_selectives.clone(),
                    stdlib_wildcards: prog.stdlib_wildcards.clone(),
                    source_digest: Some(prog.source_digest),
                };
                store(&slug, modules, &meta);
            }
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
    embed: Option<PathBuf>,
    output: Option<PathBuf>,
    features: &FeatureSelection,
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
    let p = Path::new(path);
    // Fail fast on an unsatisfied `[package] zz` compiler requirement.
    enforce_project_zz(p)?;
    zz_loader::validate_feature_selection(p, features)?;
    // Release mode for true native speed — unless `ZZ_NATIVE_DEV=1`
    // (parity sweeps: `-O0 -g`, no LTO, ~4x faster clang per fixture;
    // same generated C, separate cache entries via the fingerprint).
    let mode = if std::env::var("ZZ_NATIVE_DEV").is_ok() {
        BuildMode::Dev
    } else {
        BuildMode::Release
    };
    let auto_output = output.is_none();
    let rel = ReleaseOptions {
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
    let mut auto_tmp: Option<PathBuf> = None;
    let rel = if auto_output {
        static RUN_COUNTER: AtomicU64 = AtomicU64::new(0);
        let uniq = RUN_COUNTER.fetch_add(1, Ordering::SeqCst);
        let tmp = std::env::temp_dir().join(format!("zz-run-native-{}-{uniq}", std::process::id()));
        auto_tmp = Some(tmp.clone());
        ReleaseOptions {
            output: Some(tmp.join("zz_out")),
            ..rel
        }
    } else {
        rel
    };
    // Publish through the normal destination, then execute a private
    // staged copy: concurrent same-named publishes can never swap the
    // binary mid-exec.
    let obs = NoopObserver;
    let entry_ns = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let content_fp = frontend_source_fingerprint(p)?;
    let prog = compile_frontend_for_aot(p, &entry_ns, features, &content_fp, false, &obs)
        .map_err(|e| e.to_string())?;
    let backend = zz_build::backend::NativeBackend::new(mode, rel);
    let artifact = backend.compile(&prog).map_err(|e| e.to_string())?;
    let (bin, cleanup) = stage_exec_copy(match &artifact {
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
