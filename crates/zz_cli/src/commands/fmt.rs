//! Phase D: `fmt` command extracted from `main.rs`.
//!
//! Contains `fmt_cmd` and `fmt_command`.

use std::path::PathBuf;
use std::process::ExitCode;

use serde::Serialize;
use zz_fmt::config::FmtConfig;

use super::helpers::{parse_path_and_flags, wants_help};

/// Result of checking one file with `zz fmt --check --format json`.
#[derive(Serialize)]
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
pub(crate) fn fmt_command(
    path_arg: Option<String>,
    check_only: bool,
    stdin: bool,
    config: &FmtConfig,
    format_json: bool,
    range: Option<(usize, usize)>,
    format_diff: bool,
) -> Result<bool, String> {
    use std::io::Read as _;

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
    let base = PathBuf::from(raw);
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

/// `zz fmt [FLAGS] [PATH]` dispatch entry.
pub(crate) fn fmt_cmd(rest: &[String]) -> ExitCode {
    if wants_help(rest) {
        super::helpers::print_subcommand_help("fmt");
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
    let check_only = flags.contains(&"--check".to_string()) || flags.contains(&"-c".to_string());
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
        eprintln!("zz: `--diff` cannot be combined with --check, --stdin, or --format json");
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
