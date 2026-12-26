//! Phase D: `check`/`fix` command group extracted from `main.rs`.
//!
//! Contains `check_cmd`, `fix_cmd`, `check_or_fix_path`, `CheckDedupe`,
//! `check_plugin_project`, and the `tests` / `plugin_tests` modules.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use zz_diag_core::{LevelSet, LintGroup, LintLevel};
use zz_frontend::diag::{
    error_code_kind, render_to_string, ColorMode as FrontendColorMode, Files, FixSafety, Severity,
};
use zz_frontend::span::Span;
use zz_hir::callgraph;
use zz_loader::{find_project_root, CheckerConfig};
use zz_plugin::load_manifest;
use zz_pm::manifest::FeatureSelection;

#[cfg(test)]
use tempfile::TempDir;

use super::helpers::{line_col, normalized_module_name, same_source_path};

/// `zz check [FLAGS] [PATH]` dispatch entry.
pub(crate) fn check_cmd(rest: &[String]) -> ExitCode {
    if super::helpers::wants_help(rest) {
        super::helpers::print_subcommand_help("check");
        return ExitCode::SUCCESS;
    }
    // Feature gates (#488): strip before the path/flags split.
    let (features, check_args) = match super::helpers::extract_feature_flags(rest) {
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
    let (color_mode, rest_colorless) = match super::helpers::extract_color_flag(&rest) {
        Ok(parsed) => parsed,
        Err(msg) => {
            eprintln!("zz: {msg}");
            return ExitCode::FAILURE;
        }
    };
    // Lint levels: `--allow <group>`, `--deny <group>`, `--warn <group>`
    // (group in {unused, match, naming, style}). Defaults every group to Warn.
    let mut levels = LevelSet::default();
    let mut warn_dead_suppression = false;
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
        if a == "--warn-dead-suppression" {
            warn_dead_suppression = true;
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
    let (path, flags) = super::helpers::parse_path_and_flags(&rest_filtered);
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
    let config = CheckerConfig {
        warn_dead_suppression,
        // `zz check` (VM/frontend) does not consume `span_types`, so skip the
        // per-expression HashMap insert + clone that populates it.
        needs_span_types: false,
    };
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
            config,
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
            config,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(msg) => {
                eprintln!("zz: {msg}");
                ExitCode::FAILURE
            }
        }
    }
}

/// `zz fix [FLAGS] [PATH]` dispatch entry.
pub(crate) fn fix_cmd(rest: &[String]) -> ExitCode {
    // `--help` prints usage and exits without touching a single
    // file (#586): the old behavior parsed `--help` as a flag,
    // defaulted the path to `.` and rewrote the whole project.
    if super::helpers::wants_help(rest) {
        super::helpers::print_subcommand_help("fix");
        return ExitCode::SUCCESS;
    }
    let (path, flags) = super::helpers::parse_path_and_flags(rest);
    let has_hard = flags.contains(&"--hard".to_string());
    let has_interactive = flags.contains(&"--interactive".to_string());
    let interactive = has_interactive && !has_hard;
    let (color_mode, _) = match super::helpers::extract_color_flag(&flags) {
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
        &FeatureSelection::default(),
        levels,
        CheckerConfig::default(),
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("zz: {msg}");
            ExitCode::FAILURE
        }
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

/// Check-time plugin validation (#238). Rendered as `zz check` errors so
/// drift and broken manifests fail at check time, never at `dlsym` time.
fn check_plugin_project(root: &std::path::Path) -> Result<(), String> {
    let zzi_path = root.join("plugin.zzi");
    let toml_path = root.join("zz.toml");

    // 1. Manifest headers + zzi grammar + C-ABI-safe types.
    let zzi = load_manifest(&zzi_path).map_err(|e| {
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
        let sources: Vec<String> = fs::read_dir(&csrc_dir)
            .map_err(|e| format!("cannot read csrc/: {e}"))?
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().map(|ext| ext == "c").unwrap_or(false))
            .map(|e| fs::read_to_string(e.path()).unwrap_or_default())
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn check_or_fix_path(
    path_arg: &Option<String>,
    do_fix: bool,
    interactive: bool,
    force: bool,
    show_stats: bool,
    format_json: bool,
    color_mode: FrontendColorMode,
    features: &FeatureSelection,
    levels: LevelSet,
    config: CheckerConfig,
) -> Result<(), String> {
    let raw = path_arg.as_deref().unwrap_or(".");
    let base = PathBuf::from(raw);
    let files = zz_fmt::discover(&[base]).map_err(|e| format!("file discovery failed: {e}"))?;

    if files.is_empty() {
        return Err(format!("no .zz files found in `{raw}`"));
    }

    // Plugin DX (#238): check-time plugin validation. When the checked tree
    // contains a `plugin.zzi`, run the validation pass once and render its
    // diagnostics as check errors (drift, bad manifest, missing csrc
    // symbols, ...) — never a runtime `dlsym` surprise.
    let plugin_root = files
        .first()
        .and_then(|p| fs::canonicalize(p).ok().and_then(|c| find_project_root(&c)));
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
    let stats_start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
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
        let mut work = zz_arena::ScopedBump::new();
        let source: &mut str = work.alloc_str(
            fs::read_to_string(path)
                .map_err(|e| format!("cannot read `{}`: {e}", path.display()))?
                .as_str(),
        );
        let path_str = path.display().to_string();

        let file_start = std::time::Instant::now();
        zz_loader::validate_feature_selection(path, features)?;
        let loaded =
            zz_loader::load_program_check_with_config(path, features, levels.clone(), config)?;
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
                HashMap::new(),
                loaded.funcs.clone(),
                loaded.structs.clone(),
                loaded.aliases.clone(),
                loaded.enums.clone(),
                loaded.traits.clone(),
                loaded.trait_impls.clone(),
            );
            let cg = callgraph::build_callgraph(&typed.program);
            let mut r2_diags: Vec<zz_frontend::diag::RawDiag> = Vec::new();
            callgraph::check_r2_globals_vs_tasks(&typed.program, &cg, &mut r2_diags);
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
                    fs::write(path, &new_source)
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
                zz_loader::load_program_check_with_config(path, features, levels.clone(), config)
                    .map_err(|e| format!("cannot re-check `{path_str}`: {e}"))?;
            loaded = reloaded;
        }

        // Fix mode: print remaining diagnostics (warnings without fixits,
        // errors that could not be fixed) after the fix fixed-point, so they
        // are not silently dropped when `--fix` changes nothing.
        for e in &loaded.errors {
            let mut files_ctx = Files::new();
            let id = files_ctx.add(e.name.clone(), e.source.clone());
            eprint!("{}", render_to_string(&files_ctx, id, &e.diags, color_mode));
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
        let total_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0)
            * 1000.0
            - stats_start * 1000.0;
        eprintln!(
            "stats: {stat_files} files, {stat_modules} modules ({} cached, {} checked), seed {stat_seed} funcs, {total_ms:.1}ms total",
            stat_hits, stat_misses,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zz_frontend::diag::{warning_at, ColorMode};
    use zz_frontend::span::Span;

    fn write_temp(src: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "zz_check_test_{}_{}.zz",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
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
                &FeatureSelection::default(),
                LevelSet::default(),
                CheckerConfig::default(),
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
                &FeatureSelection::default(),
                LevelSet::default(),
                CheckerConfig::default(),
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
mod plugin_tests {
    use super::*;

    fn plugin_root() -> TempDir {
        TempDir::new().unwrap()
    }

    fn write_zzi(root: &std::path::Path, content: &str) {
        fs::write(root.join("plugin.zzi"), content).unwrap();
    }

    fn write_toml(root: &std::path::Path, content: &str) {
        fs::write(root.join("zz.toml"), content).unwrap();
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
        fs::create_dir_all(root.path().join("csrc")).unwrap();
        fs::write(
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
        fs::create_dir_all(root.path().join("csrc")).unwrap();
        fs::write(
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
        fs::create_dir_all(root.path().join("csrc")).unwrap();
        // only `ping` defined; `absent` missing.
        fs::write(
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
