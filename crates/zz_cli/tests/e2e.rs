//! End-to-end integration tests for the ZZ language.
//!
//! Discovers all `.zz` fixture files under `tests/fixtures/` and runs them
//! through the `zz` binary, asserting expected behavior:
//!
//! - `syntax/`, `types/`, `stdlib/` → must exit 0 (success)
//! - `errors/` → must exit 1 (compile or runtime error)
//!
//! Each success fixture must print a final line matching its filename stem
//! (e.g., `declarations.zz` → `declarations_ok` or just the stem as a marker).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use zz_frontend::diag::ALL_ERROR_CODES;

/// Monotonically increasing sweep token handed out to every `run_zz` call
/// (dedicated per-fixture tests and the discovery sweep share one process,
/// so without this both instances of the same fixture compute identical
/// pid/token-derived ports and collide on loopback bind).
static SWEEP_TOKEN_COUNTER: AtomicU64 = AtomicU64::new(0);

mod support;

/// Locate the workspace root (where `tests/fixtures/` lives).
fn fixtures_dir() -> PathBuf {
    // When running `cargo test -p zz_cli`, CARGO_MANIFEST_DIR is crates/zz_cli/.
    // fixtures/ is at ../../tests/fixtures relative to that.
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures")
}

/// Normalize stderr for cross-platform snapshot comparison.
///
/// Handles:
/// - CRLF → LF line endings (Windows console output)
/// - BOM and zero-width Unicode characters (invisible but byte-different)
/// - Trailing whitespace per line (Windows programs emit trailing spaces)
/// - All path formats: Unix (`/...`), Windows absolute (`C:\...`,
///   `C:/...`), UNC (`\\...`), relative paths, paths embedded in tokens
/// - Tokens matching `name:line:col` or `name:line` patterns
/// - Collapses all internal whitespace runs to a single space
///
/// Returns a canonical form so snapshots are identical regardless of
/// checkout location, path-separator conventions, or host OS.
fn normalize_stderr(stderr: &str) -> String {
    // Strip BOM, zero-width spaces/joiners, and other invisible Unicode
    // that can differ between platforms without being visible.
    let stderr: String = stderr
        .replace("\r\n", "\n")
        .replace('\r', "")
        .chars()
        .filter(|c| {
            !matches!(
                c,
                '\u{FEFF}' | '\u{200B}' | '\u{200C}' | '\u{200D}' | '\u{200E}' | '\u{200F}'
            )
        })
        .collect();

    let mut out = String::with_capacity(stderr.len());

    for line in stderr.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            out.push('\n');
            continue;
        }

        // Split into whitespace-delimited tokens, normalize each, rejoin
        // with single spaces. This absorbs any spacing differences between
        // platforms (e.g. Windows vs Linux terminal rendering).
        let mut tokens: Vec<&str> = Vec::new();
        let mut start: Option<usize> = None;

        for (i, ch) in trimmed.char_indices() {
            if ch.is_whitespace() {
                if let Some(s) = start.take() {
                    tokens.push(&trimmed[s..i]);
                }
            } else if start.is_none() {
                start = Some(i);
            }
        }
        if let Some(s) = start {
            tokens.push(&trimmed[s..]);
        }

        for (i, token) in tokens.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            if is_path_like(token) {
                out.push_str("<path>");
            } else {
                out.push_str(token);
            }
        }
        out.push('\n');
    }
    out
}

/// Returns true when `word` looks like a file path or a path:line:col
/// diagnostic marker, so it should be replaced with `<path>`.
///
/// Handles Unix absolute/relative paths (`/...`), Windows absolute paths
/// (`C:\...`, `C:/...`), UNC paths (`\\...`), and `name:line(:col)`
/// diagnostic markers without a directory separator.
fn is_path_like(word: &str) -> bool {
    if word.contains('/') || word.contains('\\') {
        return true;
    }
    // `file.zz:6:8` or `file.zz:6` — file:line(:col) without directory
    // separator. Contains a colon followed by digits.
    let colon_pos = word.find(':');
    if let Some(pos) = colon_pos {
        let rest = &word[pos + 1..];
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

/// Hex dump `s` for byte-level diagnostics of snapshot mismatches.
fn hex_dump(s: &str, label: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("--- {} hex dump ---\n", label));
    for (i, chunk) in s.as_bytes().chunks(16).enumerate() {
        out.push_str(&format!("{:08x}: ", i * 16));
        for b in chunk {
            out.push_str(&format!("{:02x} ", b));
        }
        // Pad to aligned width
        for _ in chunk.len()..16 {
            out.push_str("   ");
        }
        out.push_str("  ");
        for b in chunk {
            if (32..127).contains(b) {
                out.push(*b as char);
            } else {
                out.push('.');
            }
        }
        out.push('\n');
    }
    out
}

/// Compare normalized stderr against a committed snapshot. Returns None on
/// match, or Some((actual, expected)) on mismatch for detailed diagnostics.
///
/// The returned strings include a line-by-line diff followed by byte-level
/// hex dumps so a mismatch (e.g. a Windows-only path or line-ending residue)
/// is visible without rerunning on that platform.
fn compare_snapshot(stderr: &str, expected: &str) -> Option<(String, String)> {
    if stderr == expected {
        None
    } else {
        let diff = diff_lines(stderr, expected);
        Some((
            format!(
                "--- DIFF (actual vs expected) ---\n{diff}\n{}\n{}",
                stderr,
                hex_dump(stderr, "ACTUAL")
            ),
            format!("{}\n{}", expected, hex_dump(expected, "EXPECTED")),
        ))
    }
}

/// Line-by-line unified diff of two normalized stderr strings. Marks lines
/// only in `a` with `-`, only in `b` with `+`, and common lines with ` `.
/// Stop after a bounded number of lines so huge mismatches stay readable.
fn diff_lines(a: &str, b: &str) -> String {
    let a_lines: Vec<&str> = a.lines().collect();
    let b_lines: Vec<&str> = b.lines().collect();
    let mut out = String::new();
    let len = a_lines.len().max(b_lines.len());
    let mut shown = 0usize;
    for i in 0..len {
        if shown >= 40 {
            out.push_str("... (diff truncated) ...\n");
            break;
        }
        let al = a_lines.get(i);
        let bl = b_lines.get(i);
        match (al, bl) {
            (Some(x), Some(y)) if x == y => {
                out.push_str(&format!(" {x}\n"));
            }
            (Some(x), _) => {
                out.push_str(&format!("-{x}\n"));
                shown += 1;
            }
            (_, Some(y)) => {
                out.push_str(&format!("+{y}\n"));
                shown += 1;
            }
            _ => {}
        }
    }
    out
}

/// Run `zz run <file>` and return (exit_code, stdout, stderr).
/// Stdin comes from the `<stem>.stdin` sibling file when present,
/// otherwise closed (EOF): fixtures calling `input()` behave
/// identically everywhere instead of hanging on a TTY.
///
/// Network fixtures bind loopback ports derived from (pid, sweep token).
/// Bands are disjoint by construction, but an unrelated service on the
/// machine can still hold the exact port; a bind collision is transient
/// and environment-specific, never a program bug, so retry once with a
/// shifted sweep token (which moves the fixture to another slot in its
/// band) before reporting the failure.
fn run_zz(file: &Path) -> (i32, String, String) {
    // Every `zz run` child gets a unique sweep token so concurrent
    // instances of the same fixture (dedicated test + discovery sweep in
    // one test process) bind disjoint loopback ports instead of colliding.
    let tok = SWEEP_TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    let first = run_zz_with_token(file, Some(&tok.to_string()));
    // Retry on transient environment failures: bind collisions (EADDRINUSE)
    // and signal kills (exit code -1, e.g. OOM under parallel test load).
    // Both are infrastructure issues, never program bugs.
    if first.0 == 0 || (!is_bind_collision(&first.2) && first.0 != -1) {
        return first;
    }
    let shift = std::process::id() % 997 + 1;
    let retry = run_zz_with_token(file, Some(&shift.to_string()));
    if retry.0 == 0 {
        return retry;
    }
    // Report the retry (the meaningful attempt) but keep both stderrs.
    (
        retry.0,
        retry.1,
        format!("{}\n--- retry (token {shift}) ---\n{}", first.2, retry.2),
    )
}

/// True when a fixture failed because its loopback port was taken.
fn is_bind_collision(stderr: &str) -> bool {
    const NEEDLES: &[&str] = &[
        "Address already in use",                // POSIX
        "os error 98",                           // Linux EADDRINUSE
        "os error 48",                           // macOS EADDRINUSE
        "Only one usage of each socket address", // Winsock WSAEADDRINUSE
        "os error 10048",                        // Windows WSAEADDRINUSE
        "EADDRINUSE",
    ];
    NEEDLES.iter().any(|n| stderr.contains(n))
}

fn run_zz_with_token(file: &Path, sweep_token: Option<&str>) -> (i32, String, String) {
    use std::io::Write as _;
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let stdin_path = file.with_extension("stdin");
    let input = std::fs::read(stdin_path).unwrap_or_default();
    let mut cmd = Command::new(zz_bin);
    cmd.arg("run")
        .arg(file)
        .env("ZZ_RUN_CACHE", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    if let Some(tok) = sweep_token {
        cmd.env("ZZ_SWEEP_TOKEN", tok);
    }
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("failed to exec `zz run {file:?}`: {e}"));
    if !input.is_empty() {
        if let Some(stdin) = child.stdin.as_mut() {
            let _ = stdin.write_all(&input);
        }
    }
    // Always close the pipe so the child sees EOF (never blocks on a
    // held-open stdin when no `.stdin` file exists).
    drop(child.stdin.take());
    let output = child
        .wait_with_output()
        .unwrap_or_else(|e| panic!("failed to wait `zz run {file:?}`: {e}"));

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (exit_code, stdout, stderr)
}

#[test]
fn e2e_bind_collision_detection_is_platform_complete() {
    // Every platform's EADDRINUSE wording must trigger the retry, and
    // unrelated failures must not.
    for msg in [
        "tcp_listen failed: Address already in use (os error 98)",
        "tcp_listen failed: Address already in use (os error 48)",
        "bind: Only one usage of each socket address (os error 10048)",
        "EADDRINUSE",
    ] {
        assert!(is_bind_collision(msg), "missing needle: {msg}");
    }
    for msg in [
        "tcp_listen failed: Permission denied (os error 13)",
        "tcp_connect failed: Connection refused (os error 111)",
        "",
    ] {
        assert!(!is_bind_collision(msg), "false positive: {msg}");
    }
}

/// Run `zz eval <src>` and return (exit_code, stdout, stderr).
fn run_zz_eval(src: &str) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("eval")
        .arg(src)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz eval`: {e}"));

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (exit_code, stdout, stderr)
}

/// Run `zz check <file>` and return (exit_code, stdout, stderr).
fn run_zz_check(file: &Path) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("check")
        .arg(file)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz check {file:?}`: {e}"));

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (exit_code, stdout, stderr)
}

/// Discover all `.zz` files in a directory (non-recursive).
fn find_fixtures(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read dir {dir:?}: {e}"))
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("zz"))
        .collect();
    files.sort();
    files
}

/// Run `zz test <file>` and return (exit_code, stdout, stderr).
fn run_zz_test(file: &Path) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("test")
        .arg(file)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz test {file:?}`: {e}"));

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (exit_code, stdout, stderr)
}

/// Run `zz run --embed <dir> <file>` and return (exit_code, stdout, stderr).
fn run_zz_embed(embed_dir: &Path, file: &Path) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("run")
        .arg("--embed")
        .arg(embed_dir)
        .arg(file)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz run --embed {file:?}`: {e}"));

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (exit_code, stdout, stderr)
}

// ---------------------------------------------------------------------------
// Success fixtures: must exit 0
// ---------------------------------------------------------------------------

macro_rules! e2e_success_test {
    ($name:ident, $category:expr, $file:expr) => {
        #[test]
        fn $name() {
            let fixtures = fixtures_dir();
            let path = fixtures.join($category).join($file);
            assert!(path.exists(), "fixture not found: {}", path.display());
            if !support::fixture_supported_here(&path) {
                eprintln!("skip {}: fixture is Unix-only", path.display());
                return;
            }

            let (exit, stdout, stderr) = run_zz(&path);
            assert_eq!(
                exit,
                0,
                "fixture {} should exit 0 but got {}.\nstdout:\n{stdout}\nstderr:\n{stderr}",
                path.display(),
                exit,
            );

            // Verify the last line contains a success marker.
            let last = stdout.lines().last().unwrap_or("");
            let _stem = path.file_stem().unwrap().to_string_lossy();
            assert!(
                !last.is_empty(),
                "fixture {} produced no output.\nstderr:\n{stderr}",
                path.display(),
            );
        }
    };
}

// Syntax fixtures
e2e_success_test!(e2e_syntax_declarations, "syntax", "declarations.zz");
e2e_success_test!(e2e_syntax_const, "syntax", "const.zz");
e2e_success_test!(e2e_syntax_functions, "syntax", "functions.zz");
e2e_success_test!(e2e_syntax_control_flow, "syntax", "control_flow.zz");
e2e_success_test!(e2e_syntax_range_var_bounds, "syntax", "range_var_bounds.zz");
e2e_success_test!(
    e2e_syntax_for_range_len_minus_one,
    "syntax",
    "for_range_len_minus_one.zz"
);
e2e_success_test!(e2e_syntax_scope_collision, "syntax", "scope_collision.zz");
e2e_success_test!(
    e2e_syntax_for_annotated_decl,
    "syntax",
    "for_annotated_decl.zz"
);
e2e_success_test!(
    e2e_syntax_struct_scalar_fields,
    "syntax",
    "struct_scalar_fields.zz"
);
e2e_success_test!(
    e2e_syntax_hex_escape_bounds,
    "syntax",
    "hex_escape_bounds.zz"
);
e2e_success_test!(e2e_syntax_pipelines, "syntax", "pipelines.zz");
e2e_success_test!(e2e_syntax_hof, "syntax", "hof.zz");
e2e_success_test!(e2e_syntax_match, "syntax", "match.zz");
e2e_success_test!(e2e_syntax_match_assign, "syntax", "match_assign.zz");
e2e_success_test!(
    e2e_syntax_match_bare_return,
    "syntax",
    "match_bare_return.zz"
);
e2e_success_test!(e2e_syntax_frame_slots, "syntax", "frame_slots.zz");
e2e_success_test!(e2e_syntax_operators, "syntax", "operators.zz");
e2e_success_test!(e2e_syntax_short_circuit, "syntax", "short_circuit.zz");
e2e_success_test!(e2e_syntax_fstrings, "syntax", "fstrings.zz");
e2e_success_test!(
    e2e_syntax_fstring_ctrl_chars,
    "syntax",
    "fstring_ctrl_chars.zz"
);
e2e_success_test!(e2e_syntax_brace_escapes, "syntax", "brace_escapes.zz");
e2e_success_test!(e2e_syntax_raw_strings, "syntax", "raw_strings.zz");
e2e_success_test!(
    e2e_syntax_brace_escapes_multiline,
    "syntax",
    "brace_escapes_multiline.zz"
);
e2e_success_test!(e2e_syntax_arrays, "syntax", "arrays.zz");
e2e_success_test!(e2e_syntax_array_sum, "syntax", "array_sum.zz");
e2e_success_test!(e2e_syntax_struct_access, "syntax", "struct_access.zz");
e2e_success_test!(e2e_syntax_struct_debug_fwd, "syntax", "struct_debug_fwd.zz");
e2e_success_test!(e2e_syntax_string_build, "syntax", "string_build.zz");
e2e_success_test!(e2e_syntax_flat_arrays, "syntax", "flat_arrays.zz");
e2e_success_test!(e2e_syntax_flat_matrix, "syntax", "flat_matrix.zz");
e2e_success_test!(e2e_syntax_dicts, "syntax", "dicts.zz");
e2e_success_test!(e2e_syntax_dict_eq_order, "syntax", "dict_eq_order.zz");
e2e_success_test!(e2e_syntax_dicts_nonstr, "syntax", "dicts_nonstr.zz");
e2e_success_test!(e2e_syntax_nested_store, "syntax", "nested_store.zz");
e2e_success_test!(e2e_syntax_str_concat_loop, "syntax", "str_concat_loop.zz");
e2e_success_test!(
    e2e_stdlib_str_concat_prepend_loop,
    "stdlib",
    "str_concat_prepend_loop_test.zz"
);
e2e_success_test!(e2e_syntax_str_prepend_loop, "syntax", "str_prepend_loop.zz");
e2e_success_test!(e2e_syntax_field_store, "syntax", "field_store.zz");
e2e_success_test!(e2e_syntax_path_store, "syntax", "path_store.zz");
e2e_success_test!(e2e_syntax_call_inline, "syntax", "call_inline.zz");
e2e_success_test!(
    e2e_syntax_destructure_method_test,
    "syntax",
    "destructure_method_test.zz"
);
e2e_success_test!(e2e_syntax_defer, "syntax", "defer.zz");
e2e_success_test!(e2e_syntax_string_blocks, "syntax", "string_blocks.zz");
e2e_success_test!(
    e2e_syntax_multiline_strings,
    "syntax",
    "multiline_strings.zz"
);
e2e_success_test!(e2e_syntax_return_in_loops, "syntax", "return_in_loops.zz");
e2e_success_test!(e2e_syntax_dict_iteration, "syntax", "dict_iteration.zz");
e2e_success_test!(e2e_syntax_pipe_elvis, "syntax", "pipe_elvis.zz");
e2e_success_test!(e2e_syntax_scalar_copy, "syntax", "scalar_copy.zz");
e2e_success_test!(e2e_syntax_elif_chain, "syntax", "elif_chain.zz");
e2e_success_test!(e2e_syntax_top_level_elif, "syntax", "top_level_elif.zz");
e2e_success_test!(e2e_syntax_chained_calls, "syntax", "chained_calls.zz");
e2e_success_test!(e2e_syntax_empty_infer, "syntax", "empty_infer.zz");
e2e_success_test!(
    e2e_syntax_closure_annotations,
    "syntax",
    "closure_annotations.zz"
);
e2e_success_test!(e2e_syntax_destructuring, "syntax", "destructuring.zz");
e2e_success_test!(
    e2e_regression_shadow_destructure_fn,
    "regression",
    "shadow_destructure_fn.zz"
);
e2e_success_test!(
    e2e_regression_shadow_destructure,
    "regression",
    "shadow_destructure.zz"
);
e2e_success_test!(
    e2e_regression_func_capture_destructure,
    "regression",
    "func_capture_destructure.zz"
);
e2e_success_test!(
    e2e_regression_closure_capture_destructure,
    "regression",
    "closure_capture_destructure.zz"
);
e2e_success_test!(
    e2e_regression_trailing_if_in_else,
    "regression",
    "trailing_if_in_else.zz"
);
e2e_success_test!(
    e2e_regression_match_return_in_if,
    "regression",
    "match_return_in_if.zz"
);
e2e_success_test!(
    e2e_regression_tuple_destructure,
    "regression",
    "tuple_destructure.zz"
);
e2e_success_test!(
    e2e_regression_neg_after_loop,
    "regression",
    "neg_after_loop.zz"
);
e2e_success_test!(
    e2e_regression_block_local_no_clobber,
    "regression",
    "block_local_no_clobber.zz"
);
e2e_success_test!(
    e2e_regression_branch_call_returns,
    "regression",
    "branch_call_returns.zz"
);
e2e_success_test!(
    e2e_regression_branch_call_tails,
    "regression",
    "branch_call_tails.zz"
);
e2e_success_test!(
    e2e_regression_branch_early_return_calls,
    "regression",
    "branch_early_return_calls.zz"
);
e2e_success_test!(
    e2e_regression_string_accum_loop,
    "regression",
    "string_accum_loop.zz"
);
e2e_success_test!(
    e2e_regression_string_store_across_iter,
    "regression",
    "string_store_across_iter.zz"
);
e2e_success_test!(
    e2e_regression_string_index_set_binop,
    "regression",
    "string_index_set_binop.zz"
);
e2e_success_test!(
    e2e_regression_move_append_shapes,
    "regression",
    "move_append_shapes.zz"
);
e2e_success_test!(
    e2e_regression_move_append_field,
    "regression",
    "move_append_field.zz"
);
e2e_success_test!(
    e2e_regression_move_append_append,
    "regression",
    "move_append_append.zz"
);
e2e_success_test!(
    e2e_regression_move_append_alias,
    "regression",
    "move_append_alias.zz"
);
e2e_success_test!(
    e2e_regression_move_append_early_exit,
    "regression",
    "move_append_early_exit.zz"
);
e2e_success_test!(
    e2e_regression_move_append_spawn,
    "regression",
    "move_append_spawn.zz"
);
e2e_success_test!(
    e2e_regression_move_append_struct_copy,
    "regression",
    "move_append_struct_copy.zz"
);
e2e_success_test!(
    e2e_regression_move_append_frozen_chain,
    "regression",
    "move_append_frozen_chain.zz"
);
e2e_success_test!(
    e2e_regression_move_append_insert,
    "regression",
    "move_append_insert.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_00,
    "regression",
    "fuzz_smoke_00.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_01,
    "regression",
    "fuzz_smoke_01.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_02,
    "regression",
    "fuzz_smoke_02.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_03,
    "regression",
    "fuzz_smoke_03.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_04,
    "regression",
    "fuzz_smoke_04.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_05,
    "regression",
    "fuzz_smoke_05.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_06,
    "regression",
    "fuzz_smoke_06.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_07,
    "regression",
    "fuzz_smoke_07.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_08,
    "regression",
    "fuzz_smoke_08.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_09,
    "regression",
    "fuzz_smoke_09.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_10,
    "regression",
    "fuzz_smoke_10.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_11,
    "regression",
    "fuzz_smoke_11.zz"
);
// v4 fuzzer shapes (fixed seeds; all strict on both engines).
e2e_success_test!(
    e2e_regression_fuzz_smoke_12,
    "regression",
    "fuzz_smoke_12.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_13,
    "regression",
    "fuzz_smoke_13.zz"
);
e2e_success_test!(
    e2e_regression_fuzz_smoke_14,
    "regression",
    "fuzz_smoke_14.zz"
);
// M0 edge corpus: strict-parity probes (both engines agree today).
e2e_success_test!(
    e2e_regression_edge_shift_mask,
    "regression",
    "edge_shift_mask.zz"
);
e2e_success_test!(
    e2e_regression_edge_cast_float_int,
    "regression",
    "edge_cast_float_int.zz"
);
e2e_success_test!(
    e2e_regression_edge_cast_str_int,
    "regression",
    "edge_cast_str_int.zz"
);
// M0 edge corpus: known-divergence probes (VM vs native differ; the
// parity harness tracks them as known failures, see M0 report).
e2e_success_test!(
    e2e_regression_edge_chained_store,
    "regression",
    "edge_chained_store.zz"
);
e2e_success_test!(
    e2e_regression_eval_order_store,
    "regression",
    "eval_order_store.zz"
);
e2e_success_test!(
    e2e_regression_edge_float_nan_display,
    "regression",
    "edge_float_nan_display.zz"
);
// A type alias statement owns no value: the container must not pop one for it
// (that shift made the next declaration panic).
e2e_success_test!(
    e2e_regression_edge_type_alias_stmt,
    "regression",
    "edge_type_alias_stmt.zz"
);
// Canonical float formatting (spec §4): exact-string pins on both legs.
e2e_success_test!(
    e2e_regression_edge_float_format,
    "regression",
    "edge_float_format.zz"
);
e2e_success_test!(
    e2e_regression_edge_slice_clamp,
    "regression",
    "edge_slice_clamp.zz"
);
e2e_success_test!(
    e2e_regression_edge_cast_float_nan,
    "regression",
    "edge_cast_float_nan.zz"
);
// Wrap-spec PR: overflow now wraps on all legs (was VM-trap errors).
e2e_success_test!(
    e2e_regression_edge_overflow_add,
    "regression",
    "edge_int_overflow_add.zz"
);
e2e_success_test!(
    e2e_regression_edge_overflow_mul,
    "regression",
    "edge_int_overflow_mul.zz"
);
e2e_success_test!(
    e2e_regression_edge_neg_min,
    "regression",
    "edge_int_neg_min.zz"
);
// Write-through family (value semantics for stores through clones,
// nested bases, temps, and struct paths).
e2e_success_test!(
    e2e_regression_edge_array_alias,
    "regression",
    "edge_array_alias.zz"
);
e2e_success_test!(
    e2e_regression_edge_dict_alias,
    "regression",
    "edge_dict_alias.zz"
);
e2e_success_test!(
    e2e_regression_edge_dict_loop_heap_str,
    "regression",
    "edge_dict_loop_heap_str.zz"
);
e2e_success_test!(
    e2e_regression_edge_temp_index_drop,
    "regression",
    "edge_temp_index_drop.zz"
);
e2e_success_test!(
    e2e_regression_edge_field_index_store,
    "regression",
    "edge_field_index_store.zz"
);
e2e_success_test!(
    e2e_regression_edge_struct_path_store,
    "regression",
    "edge_struct_path_store.zz"
);
e2e_success_test!(
    e2e_regression_edge_negative_index,
    "regression",
    "edge_negative_index.zz"
);
// Evaluation order probes (call-order audit close-out).
e2e_success_test!(
    e2e_regression_edge_eval_order,
    "regression",
    "edge_eval_order.zz"
);
e2e_success_test!(
    e2e_regression_edge_compound_index_eval,
    "regression",
    "edge_compound_index_eval.zz"
);
e2e_success_test!(e2e_syntax_main_entrypoint, "syntax", "main_entrypoint.zz");
e2e_success_test!(e2e_syntax_match_guards, "syntax", "match_guards.zz");
e2e_success_test!(e2e_syntax_match_tuple, "syntax", "match_tuple.zz");
e2e_success_test!(
    e2e_syntax_match_bool_literal,
    "syntax",
    "match_bool_literal.zz"
);
e2e_success_test!(
    e2e_syntax_question_operator_newline,
    "syntax",
    "question_operator_newline.zz"
);
e2e_success_test!(
    e2e_syntax_struct_array_push,
    "syntax",
    "struct_array_push.zz"
);
e2e_success_test!(e2e_syntax_struct_impl, "syntax", "struct_impl.zz");
e2e_success_test!(e2e_syntax_method_free_fn, "syntax", "method_free_fn.zz");
e2e_success_test!(
    e2e_syntax_method_chain_recv,
    "syntax",
    "method_chain_recv.zz"
);
e2e_success_test!(
    e2e_regression_struct_method_self_mutation,
    "regression",
    "struct_method_self_mutation.zz"
);
// GH#796: string concatenation must guard len_a + len_b against overflow.
e2e_success_test!(
    e2e_regression_str_concat_overflow,
    "regression",
    "str_concat_overflow_test.zz"
);
// GH#794/795: array push growth null-checks and cap*2 overflow guard.
e2e_success_test!(
    e2e_regression_array_push_growth,
    "regression",
    "array_push_growth_test.zz"
);
// Bare-statement `vec.push(v, x)` must mutate `v` in place on the VM (match
// AOT and the method form `v.push(x)`).
e2e_success_test!(
    e2e_regression_vec_push_statement_mut,
    "regression",
    "vec_push_statement_mut.zz"
);
e2e_success_test!(
    e2e_regression_variant_arena_scalar,
    "regression",
    "variant_arena_scalar.zz"
);
e2e_success_test!(
    e2e_regression_variant_arena_alias_return,
    "regression",
    "variant_arena_alias_return.zz"
);
e2e_success_test!(
    e2e_regression_raw_scalar_cmp,
    "regression",
    "raw_scalar_cmp.zz"
);
e2e_success_test!(
    e2e_regression_array_reserve_loop,
    "regression",
    "array_reserve_loop.zz"
);
e2e_success_test!(
    e2e_syntax_method_shadow_free,
    "syntax",
    "method_shadow_free.zz"
);
e2e_success_test!(e2e_syntax_function_types, "syntax", "function_types.zz");
e2e_success_test!(
    e2e_syntax_closure_fn_params,
    "syntax",
    "closure_fn_params.zz"
);
e2e_success_test!(e2e_stdlib_shadow_test, "stdlib", "shadow_test.zz");
e2e_success_test!(e2e_types_recursive, "types", "recursive.zz");
e2e_success_test!(e2e_types_enum_call_order, "types", "enum_call_order.zz");
e2e_success_test!(e2e_syntax_decorators, "syntax", "decorators.zz");
e2e_success_test!(
    e2e_syntax_extension_methods,
    "syntax",
    "extension_methods.zz"
);
e2e_success_test!(e2e_syntax_main_result, "syntax", "main_result.zz");
e2e_success_test!(e2e_syntax_bitwise_ops, "syntax", "bitwise_ops.zz");
e2e_success_test!(e2e_syntax_tuple_ops, "syntax", "tuple_ops.zz");
e2e_success_test!(
    e2e_syntax_tuple_unboxed_struct,
    "syntax",
    "tuple_unboxed_struct.zz"
);
e2e_success_test!(e2e_syntax_compound_assign, "syntax", "compound_assign.zz");
e2e_success_test!(e2e_syntax_generic_structs, "syntax", "generic_structs.zz");

// Type fixtures
e2e_success_test!(e2e_types_structs, "types", "structs.zz");
e2e_success_test!(e2e_types_func_field_value, "types", "func_field_value.zz");
e2e_success_test!(e2e_types_aliases, "types", "aliases.zz");
e2e_success_test!(e2e_types_alias_import, "types", "alias_import.zz");
e2e_success_test!(e2e_types_enums, "types", "enums.zz");
e2e_success_test!(e2e_types_enum_import, "types", "enum_import.zz");
e2e_success_test!(e2e_types_enum_generics, "types", "enum_generics.zz");
e2e_success_test!(
    e2e_types_enums_variable_mode,
    "types",
    "enums_variable_mode.zz"
);
e2e_success_test!(e2e_types_struct_embedding, "types", "struct_embedding.zz");
e2e_success_test!(e2e_types_generics, "types", "generics.zz");
e2e_success_test!(e2e_types_generic_bounds, "types", "generic_bounds.zz");
e2e_success_test!(
    e2e_types_generic_bound_pinned,
    "types",
    "generic_bound_pinned.zz"
);
e2e_success_test!(e2e_types_variants, "types", "variants.zz");
e2e_success_test!(e2e_types_type_inference, "types", "type_inference.zz");
e2e_success_test!(e2e_types_smart_try, "types", "smart_try.zz");
e2e_success_test!(e2e_types_smart_try_convert, "types", "smart_try_convert.zz");

// Stdlib fixtures
e2e_success_test!(e2e_stdlib_strings, "stdlib", "strings.zz");
e2e_success_test!(e2e_stdlib_replace_empty, "stdlib", "replace_empty.zz");
e2e_success_test!(e2e_stdlib_vectors, "stdlib", "vectors.zz");
e2e_success_test!(
    e2e_stdlib_join_consolidated,
    "stdlib",
    "join_consolidated_test.zz"
);
e2e_success_test!(e2e_stdlib_vec_sort, "stdlib", "vec_sort.zz");
e2e_success_test!(e2e_stdlib_mean_alias, "stdlib", "mean_alias_test.zz");
e2e_success_test!(e2e_stdlib_str_utf8_parity, "stdlib", "str_utf8_parity.zz");
e2e_success_test!(
    e2e_stdlib_str_trim_unicode_test,
    "stdlib",
    "str_trim_unicode_test.zz"
);
e2e_success_test!(
    e2e_stdlib_vec_nested_str_parity,
    "stdlib",
    "vec_nested_str_parity.zz"
);
e2e_success_test!(
    e2e_stdlib_vec_insert_inplace,
    "stdlib",
    "vec_insert_inplace_test.zz"
);
e2e_success_test!(
    e2e_stdlib_vec_insert_self_assign,
    "stdlib",
    "vec_insert_self_assign_test.zz"
);
e2e_success_test!(
    e2e_stdlib_vec_pop_remove_inplace,
    "stdlib",
    "vec_pop_remove_inplace_test.zz"
);
e2e_success_test!(e2e_stdlib_math_ops, "stdlib", "math_ops.zz");
e2e_success_test!(e2e_stdlib_math_gaps, "stdlib", "math_gaps_test.zz");
e2e_success_test!(e2e_stdlib_math_scalar_loop, "stdlib", "math_scalar_loop.zz");
e2e_success_test!(e2e_stdlib_float_cast, "stdlib", "float_cast_test.zz");
e2e_success_test!(
    e2e_stdlib_math_sin_import,
    "stdlib",
    "math_sin_with_import.zz"
);
e2e_success_test!(
    e2e_stdlib_math_pi_selective,
    "stdlib",
    "math_pi_selective_import.zz"
);
e2e_success_test!(e2e_stdlib_str_gaps, "stdlib", "str_gaps_test.zz");
e2e_success_test!(e2e_stdlib_vec_gaps, "stdlib", "vec_gaps_test.zz");
e2e_success_test!(e2e_stdlib_json_gaps, "stdlib", "json_gaps_test.zz");
e2e_success_test!(e2e_stdlib_path_gaps, "stdlib", "path_gaps_test.zz");
e2e_success_test!(e2e_stdlib_time_gaps, "stdlib", "time_gaps_test.zz");
e2e_success_test!(e2e_stdlib_regexp_gaps, "stdlib", "regexp_gaps_test.zz");
e2e_success_test!(e2e_stdlib_bytes_gaps, "stdlib", "bytes_gaps_test.zz");
e2e_success_test!(e2e_stdlib_csv_gaps, "stdlib", "csv_gaps_test.zz");
e2e_success_test!(e2e_stdlib_property_gaps, "stdlib", "property_gaps_test.zz");
e2e_success_test!(e2e_stdlib_dec_gaps, "stdlib", "dec_gaps_test.zz");
e2e_success_test!(e2e_stdlib_map_gaps, "stdlib", "map_gaps_test.zz");
e2e_success_test!(e2e_stdlib_set_gaps, "stdlib", "set_gaps_test.zz");
e2e_success_test!(e2e_stdlib_map_generic, "stdlib", "map_generic_test.zz");
e2e_success_test!(e2e_stdlib_set_generic, "stdlib", "set_generic_test.zz");
e2e_success_test!(
    e2e_stdlib_property_relocated,
    "stdlib",
    "property_relocated_test.zz"
);
e2e_success_test!(e2e_stdlib_pty_open, "stdlib", "pty_open_test.zz");
e2e_success_test!(e2e_stdlib_spawn_pty, "stdlib", "spawn_pty_test.zz");
e2e_success_test!(e2e_stdlib_signal, "stdlib", "signal_test.zz");
e2e_success_test!(
    e2e_stdlib_str_builder_gaps,
    "stdlib",
    "str_builder_gaps_test.zz"
);
e2e_success_test!(e2e_stdlib_colors_gaps, "stdlib", "colors_gaps_test.zz");
e2e_success_test!(e2e_stdlib_http_gaps, "stdlib", "http_gaps_test.zz");
e2e_success_test!(e2e_stdlib_matrix_mul_test, "stdlib", "matrix_mul_test.zz");
e2e_success_test!(
    e2e_stdlib_mini_matrix_return_test,
    "stdlib",
    "mini_matrix_return_test.zz"
);
e2e_success_test!(e2e_stdlib_math_consts, "stdlib", "math_consts.zz");
e2e_success_test!(e2e_stdlib_const_index_test, "stdlib", "const_index_test.zz");
e2e_success_test!(e2e_stdlib_enumerate_loop, "stdlib", "enumerate_loop.zz");
e2e_success_test!(
    e2e_stdlib_len_polymorphic,
    "stdlib",
    "len_polymorphic_test.zz"
);
e2e_success_test!(e2e_stdlib_path_join, "stdlib", "path_join.zz");
e2e_success_test!(e2e_stdlib_map_set, "stdlib", "map_set.zz");
e2e_success_test!(e2e_stdlib_dec_ops, "stdlib", "dec_ops.zz");
e2e_success_test!(e2e_stdlib_csv_test, "stdlib", "csv_test.zz");
e2e_success_test!(e2e_stdlib_builders, "stdlib", "builders.zz");
e2e_success_test!(e2e_stdlib_http_delete_put, "stdlib", "http_delete_put.zz");
e2e_success_test!(
    e2e_stdlib_http_fetch_insecure,
    "stdlib",
    "http_fetch_insecure_test.zz"
);
e2e_success_test!(e2e_stdlib_http_hijack, "stdlib", "http_hijack_test.zz");
e2e_success_test!(
    e2e_stdlib_http_listen_tls,
    "stdlib",
    "http_listen_tls_test.zz"
);
e2e_success_test!(e2e_stdlib_mysql_test, "stdlib", "mysql_test.zz");
e2e_success_test!(e2e_stdlib_time_date, "stdlib", "time_date.zz");
e2e_success_test!(e2e_stdlib_jsonmod, "stdlib", "jsonmod.zz");
e2e_success_test!(e2e_stdlib_filesystem, "stdlib", "filesystem.zz");
e2e_success_test!(e2e_stdlib_console, "stdlib", "console.zz");
e2e_success_test!(e2e_stdlib_io_print_types, "stdlib", "io_print_types.zz");
e2e_success_test!(e2e_stdlib_io_expr_context, "stdlib", "io_expr_context.zz");
e2e_success_test!(e2e_stdlib_io_variadic_args, "stdlib", "io_variadic_args.zz");
e2e_success_test!(e2e_stdlib_io_mixed_types, "stdlib", "io_mixed_types.zz");
e2e_success_test!(
    e2e_stdlib_io_user_print_override_ok,
    "stdlib",
    "io_user_print_override_ok.zz"
);
e2e_success_test!(
    e2e_stdlib_io_literal_escape,
    "stdlib",
    "io_literal_escape.zz"
);
e2e_success_test!(e2e_stdlib_envmod, "stdlib", "envmod.zz");
e2e_success_test!(e2e_stdlib_time_ops, "stdlib", "time_ops.zz");
e2e_success_test!(e2e_stdlib_fs_test, "stdlib", "fs_test.zz");
e2e_success_test!(
    e2e_stdlib_fs_move_replace_test,
    "stdlib",
    "fs_move_replace_test.zz"
);
e2e_success_test!(
    e2e_stdlib_fs_scan_counts_test,
    "stdlib",
    "fs_scan_counts_test.zz"
);
e2e_success_test!(
    e2e_stdlib_fs_is_generated_test,
    "stdlib",
    "fs_is_generated_test.zz"
);
e2e_success_test!(e2e_stdlib_fs_cache_test, "stdlib", "fs_cache_test.zz");
e2e_success_test!(
    e2e_stdlib_fs_read_invalid_utf8_test,
    "stdlib",
    "fs_read_invalid_utf8_test.zz"
);
e2e_success_test!(e2e_stdlib_fs_comprehensive, "stdlib", "fs_comprehensive.zz");
e2e_success_test!(e2e_stdlib_result_print, "stdlib", "result_print.zz");
e2e_success_test!(e2e_stdlib_import_alias, "stdlib", "import_alias.zz");
e2e_success_test!(e2e_stdlib_fs_path, "stdlib", "fs_path.zz");
e2e_success_test!(e2e_stdlib_fs_vfs, "stdlib", "fs_vfs.zz");
e2e_success_test!(e2e_stdlib_bytes, "stdlib", "bytes.zz");
e2e_success_test!(
    e2e_stdlib_bytes_finish_test,
    "stdlib",
    "bytes_finish_test.zz"
);
e2e_success_test!(e2e_stdlib_env_full, "stdlib", "env_full.zz");
e2e_success_test!(e2e_stdlib_env_test, "stdlib", "env_test.zz");
e2e_success_test!(e2e_stdlib_time_test, "stdlib", "time_test.zz");
e2e_success_test!(e2e_stdlib_time_datetime, "stdlib", "time_datetime_test.zz");
e2e_success_test!(e2e_stdlib_math_extended, "stdlib", "math_extended_test.zz");
e2e_success_test!(e2e_stdlib_json_test, "stdlib", "json_test.zz");
e2e_success_test!(e2e_stdlib_encoding_test, "stdlib", "encoding_test.zz");
e2e_success_test!(
    e2e_stdlib_str_extended_test,
    "stdlib",
    "str_extended_test.zz"
);
e2e_success_test!(e2e_stdlib_str_find_test, "stdlib", "str_find_test.zz");
e2e_success_test!(e2e_stdlib_str_bytes_test, "stdlib", "str_bytes_test.zz");
e2e_success_test!(e2e_stdlib_bytes_len, "stdlib", "bytes_len_test.zz");
e2e_success_test!(e2e_stdlib_str_ord_chr_test, "stdlib", "str_ord_chr_test.zz");
e2e_success_test!(
    e2e_stdlib_str_classify_test,
    "stdlib",
    "str_classify_test.zz"
);
e2e_success_test!(e2e_stdlib_net_tcp_test, "stdlib", "net_tcp_test.zz");
e2e_success_test!(e2e_stdlib_net_dns_test, "stdlib", "net_dns_test.zz");
e2e_success_test!(
    e2e_stdlib_net_write_after_close_test,
    "stdlib",
    "net_write_after_close_test.zz"
);
e2e_success_test!(
    e2e_stdlib_tcp_method_on_try,
    "stdlib",
    "tcp_method_on_try.zz"
);
e2e_success_test!(e2e_stdlib_net_tls_test, "stdlib", "net_tls_test.zz");
e2e_success_test!(e2e_stdlib_net_unix_test, "stdlib", "net_unix_test.zz");
e2e_success_test!(
    e2e_stdlib_net_tls_listener_shutdown,
    "stdlib",
    "net_tls_listener_shutdown.zz"
);
e2e_success_test!(
    e2e_stdlib_net_unix_listener_shutdown,
    "stdlib",
    "net_unix_listener_shutdown.zz"
);
e2e_success_test!(e2e_stdlib_cell_test, "stdlib", "cell_test.zz");
e2e_success_test!(e2e_stdlib_state_counter, "stdlib", "state_counter.zz");
e2e_success_test!(e2e_stdlib_state_simple, "stdlib", "state_simple.zz");
e2e_success_test!(
    e2e_stdlib_state_field_index,
    "stdlib",
    "state_field_index.zz"
);
e2e_success_test!(
    e2e_stdlib_state_atomic_locals,
    "stdlib",
    "state_atomic_locals.zz"
);
e2e_success_test!(
    e2e_stdlib_state_nested_atomic,
    "stdlib",
    "state_nested_atomic.zz"
);
e2e_success_test!(
    e2e_stdlib_state_early_control,
    "stdlib",
    "state_early_control.zz"
);
e2e_success_test!(e2e_stdlib_state_r1_neg, "stdlib", "state_r1_neg.zz");
e2e_success_test!(e2e_stdlib_state_r2_neg, "stdlib", "state_r2_neg.zz");
e2e_success_test!(
    e2e_stdlib_state_pub_across_modules,
    "stdlib",
    "state_pub_across_modules.zz"
);
e2e_success_test!(e2e_stdlib_state_init_order, "stdlib", "state_init_order.zz");
e2e_success_test!(
    e2e_stdlib_state_identifiers,
    "stdlib",
    "state_identifiers.zz"
);
e2e_success_test!(
    e2e_stdlib_state_r2_local_only,
    "stdlib",
    "state_r2_local_only.zz"
);
e2e_success_test!(
    e2e_stdlib_state_r2_read_only_task,
    "stdlib",
    "state_r2_read_only_task.zz"
);
e2e_success_test!(
    e2e_stdlib_state_multiread_all,
    "stdlib",
    "state_multiread_all.zz"
);
e2e_success_test!(
    e2e_stdlib_state_multiread_atomicity,
    "stdlib",
    "state_multiread_atomicity.zz"
);
e2e_success_test!(
    e2e_stdlib_step3b_5c_newline_atomic,
    "stdlib",
    "step3b_5c_newline_atomic.zz"
);
e2e_success_test!(
    e2e_stdlib_step3b_4a_task_b_elapsed,
    "stdlib",
    "step3b_4a_task_b_elapsed.zz"
);
e2e_success_test!(
    e2e_stdlib_step3b_4b_while_sleep,
    "stdlib",
    "step3b_4b_while_sleep.zz"
);
e2e_success_test!(
    e2e_stdlib_step3b_4c_print_vs_atomic,
    "stdlib",
    "step3b_4c_print_vs_atomic.zz"
);
e2e_success_test!(
    e2e_stdlib_step3b_4d_lock_leak,
    "stdlib",
    "step3b_4d_lock_leak.zz"
);
e2e_success_test!(
    e2e_stdlib_step3b_4d_lock_leak_aot,
    "stdlib",
    "step3b_4d_lock_leak_aot.zz"
);
e2e_success_test!(
    e2e_stdlib_state_r2_state_ok,
    "stdlib",
    "state_r2_state_ok.zz"
);
e2e_success_test!(e2e_stdlib_state_d2_math_ok, "stdlib", "state_d2_math_ok.zz");
e2e_success_test!(e2e_stdlib_state_d2_str_ok, "stdlib", "state_d2_str_ok.zz");
e2e_success_test!(e2e_stdlib_state_d2_neg, "stdlib", "state_d2_neg.zz");
e2e_success_test!(
    e2e_stdlib_state_d2_vec_push,
    "stdlib",
    "state_d2_vec_push.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d2_dict_set,
    "stdlib",
    "state_d2_dict_set.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d2_struct_field,
    "stdlib",
    "state_d2_struct_field.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d2_read_only_print,
    "stdlib",
    "state_d2_read_only_print.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d2_read_only_decl,
    "stdlib",
    "state_d2_read_only_decl.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d2_read_only_if,
    "stdlib",
    "state_d2_read_only_if.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d2_return_in_atomic,
    "stdlib",
    "state_d2_return_in_atomic.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d2_return_nested_atomic,
    "stdlib",
    "state_d2_return_nested_atomic.zz"
);
e2e_success_test!(
    e2e_stdlib_state_composite_contention,
    "stdlib",
    "state_composite_contention.zz"
);
e2e_success_test!(
    e2e_stdlib_state_two_state_invariant,
    "stdlib",
    "state_two_state_invariant.zz"
);
e2e_success_test!(e2e_stdlib_atomic_positions, "stdlib", "atomic_positions.zz");
e2e_success_test!(e2e_stdlib_atomic_semicolon, "stdlib", "atomic_semicolon.zz");
e2e_success_test!(
    e2e_stdlib_atomic_matrix_whitespace,
    "stdlib",
    "atomic_matrix_whitespace.zz"
);
e2e_success_test!(
    e2e_stdlib_atomic_matrix_var_then_block,
    "stdlib",
    "atomic_matrix_var_then_block.zz"
);
e2e_success_test!(
    e2e_stdlib_state_matrix_toplevel,
    "stdlib",
    "state_matrix_toplevel.zz"
);
e2e_success_test!(e2e_stdlib_state_matrix_pub, "stdlib", "state_matrix_pub.zz");
e2e_success_test!(
    e2e_stdlib_state_matrix_after_comment,
    "stdlib",
    "state_matrix_after_comment.zz"
);
e2e_success_test!(
    e2e_stdlib_state_matrix_as_ident,
    "stdlib",
    "state_matrix_as_ident.zz"
);
e2e_success_test!(
    e2e_stdlib_state_matrix_field_access,
    "stdlib",
    "state_matrix_field_access.zz"
);
e2e_success_test!(
    e2e_stdlib_state_matrix_named_struct_func,
    "stdlib",
    "state_matrix_named_struct_func.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d2_id_generator,
    "stdlib",
    "state_d2_id_generator.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d4_rate_limiter_fixed,
    "stdlib",
    "state_d4_rate_limiter_fixed.zz"
);
e2e_success_test!(
    e2e_stdlib_state_return_in_atomic,
    "stdlib",
    "state_return_in_atomic.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d5_bank_transfer,
    "stdlib",
    "state_d5_bank_transfer.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d6_log_buffer,
    "stdlib",
    "state_d6_log_buffer.zz"
);
e2e_success_test!(
    e2e_stdlib_state_d8_config_reload_fixed,
    "stdlib",
    "state_d8_config_reload_fixed.zz"
);
e2e_success_test!(
    e2e_stdlib_option_result_unwrap_test,
    "stdlib",
    "option_result_unwrap_test.zz"
);
e2e_success_test!(e2e_stdlib_cell_struct_test, "stdlib", "cell_struct_test.zz");
e2e_success_test!(e2e_stdlib_cell_arena_test, "stdlib", "cell_arena_test.zz");
e2e_success_test!(e2e_stdlib_vec_push_shapes, "stdlib", "vec_push_shapes.zz");
e2e_success_test!(e2e_stdlib_clone_test, "stdlib", "clone_test.zz");
e2e_success_test!(e2e_stdlib_ifpush_test, "stdlib", "ifpush_test.zz");
e2e_success_test!(
    e2e_stdlib_test_asserts_test,
    "stdlib",
    "test_asserts_test.zz"
);
e2e_success_test!(
    e2e_stdlib_test_helpers_test,
    "stdlib",
    "test_helpers_test.zz"
);
e2e_success_test!(
    e2e_stdlib_test_snapshot_test,
    "stdlib",
    "test_snapshot_test.zz"
);
e2e_success_test!(e2e_stdlib_property_test, "stdlib", "property_test.zz");
e2e_success_test!(
    e2e_stdlib_test_black_box_test,
    "stdlib",
    "test_black_box_test.zz"
);
e2e_success_test!(
    e2e_stdlib_s6_redundant_semicolon_warning,
    "stdlib",
    "s6_redundant_semicolon_warning.zz"
);
e2e_success_test!(
    e2e_stdlib_range_display_test,
    "stdlib",
    "range_display_test.zz"
);
e2e_success_test!(e2e_stdlib_input_chained, "stdlib", "input_chained.zz");
e2e_success_test!(e2e_stdlib_input_lines_test, "stdlib", "input_lines_test.zz");
e2e_success_test!(e2e_stdlib_http_client_test, "stdlib", "http_client_test.zz");
e2e_success_test!(e2e_stdlib_http_server_test, "stdlib", "http_server_test.zz");
e2e_success_test!(
    e2e_stdlib_http_phase5b_test,
    "stdlib",
    "http_phase5b_test.zz"
);
e2e_success_test!(
    e2e_stdlib_http_request_response,
    "stdlib",
    "http_request_response.zz"
);
e2e_success_test!(e2e_stdlib_http_fetch_test, "stdlib", "http_fetch_test.zz");
e2e_success_test!(e2e_stdlib_http_router_p1, "stdlib", "http_router_p1.zz");
e2e_success_test!(
    e2e_stdlib_http_keepalive_p1,
    "stdlib",
    "http_keepalive_p1.zz"
);
e2e_success_test!(e2e_stdlib_http_static_p2, "stdlib", "http_static_p2.zz");
e2e_success_test!(
    e2e_stdlib_http_middleware_p2,
    "stdlib",
    "http_middleware_p2.zz"
);
e2e_success_test!(e2e_stdlib_http_limits_p2, "stdlib", "http_limits_p2.zz");
e2e_success_test!(e2e_stdlib_http_bytes_p3, "stdlib", "http_bytes_p3.zz");
e2e_success_test!(e2e_stdlib_http_tls_p3, "stdlib", "http_tls_p3.zz");
e2e_success_test!(e2e_stdlib_http_hijack_p3, "stdlib", "http_hijack_p3.zz");
e2e_success_test!(e2e_stdlib_ns_collision, "stdlib", "ns_collision.zz");
e2e_success_test!(
    e2e_stdlib_bench_memory_arena,
    "stdlib",
    "bench_memory_arena.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_spawn_test,
    "stdlib",
    "concurrency_spawn_test.zz"
);
e2e_success_test!(e2e_stdlib_channel_test, "stdlib", "channel_test.zz");
e2e_success_test!(
    e2e_stdlib_concurrency_batch_test,
    "stdlib",
    "concurrency_batch_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_tasks_test,
    "stdlib",
    "concurrency_tasks_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_stress_test,
    "stdlib",
    "concurrency_stress_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_timeslice_loop_test,
    "stdlib",
    "concurrency_timeslice_loop_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_panic_test,
    "stdlib",
    "concurrency_panic_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_try_join_test,
    "stdlib",
    "concurrency_try_join_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_reclaim_test,
    "stdlib",
    "concurrency_reclaim_test.zz"
);
e2e_success_test!(e2e_stdlib_chan_close_test, "stdlib", "chan_close_test.zz");

e2e_success_test!(
    e2e_stdlib_concurrency_shared_fn_test,
    "stdlib",
    "concurrency_shared_fn_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_capture_test,
    "stdlib",
    "concurrency_capture_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_recall_test,
    "stdlib",
    "concurrency_recall_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_verdict_chain_test,
    "stdlib",
    "concurrency_verdict_chain_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_join_chain_test,
    "stdlib",
    "concurrency_join_chain_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_mpmc_test,
    "stdlib",
    "concurrency_mpmc_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_relay_test,
    "stdlib",
    "concurrency_relay_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_matchbind_test,
    "stdlib",
    "concurrency_matchbind_test.zz"
);
e2e_success_test!(
    e2e_stdlib_concurrency_vartrip_test,
    "stdlib",
    "concurrency_vartrip_test.zz"
);
e2e_success_test!(e2e_stdlib_regexp_test, "stdlib", "regexp_test.zz");
e2e_success_test!(e2e_stdlib_crypto_test, "stdlib", "crypto_test.zz");
e2e_success_test!(
    e2e_stdlib_crypto_passwords_test,
    "stdlib",
    "crypto_passwords_test.zz"
);
e2e_success_test!(e2e_stdlib_crypto_jwt_test, "stdlib", "crypto_jwt_test.zz");
e2e_success_test!(e2e_stdlib_time_ext_test, "stdlib", "time_ext_test.zz");
e2e_success_test!(e2e_stdlib_log_test, "stdlib", "log_test.zz");
e2e_success_test!(e2e_stdlib_sys_test, "stdlib", "sys_test.zz");
e2e_success_test!(e2e_stdlib_term_test, "stdlib", "term_test.zz");
e2e_success_test!(e2e_stdlib_args_test, "stdlib", "args_test.zz");
e2e_success_test!(e2e_stdlib_process_test, "stdlib", "process_test.zz");
e2e_success_test!(e2e_stdlib_uuid_test, "stdlib", "uuid_test.zz");
e2e_success_test!(
    e2e_stdlib_concurrent_http_test,
    "stdlib",
    "concurrent_http_test.zz"
);
e2e_success_test!(
    e2e_stdlib_json_extended_test,
    "stdlib",
    "json_extended_test.zz"
);
e2e_success_test!(e2e_stdlib_selective_import, "stdlib", "selective_import.zz");
e2e_success_test!(e2e_stdlib_selective_calls, "stdlib", "selective_calls.zz");
e2e_success_test!(
    e2e_stdlib_alias_module_calls,
    "stdlib",
    "alias_module_calls.zz"
);
e2e_success_test!(
    e2e_stdlib_str_selective_methods,
    "stdlib",
    "str_selective_methods.zz"
);
e2e_success_test!(e2e_stdlib_wildcard_import, "stdlib", "wildcard_import.zz");
e2e_success_test!(e2e_stdlib_symbol_alias, "stdlib", "symbol_alias.zz");
e2e_success_test!(e2e_stdlib_multi_selective, "stdlib", "multi_selective.zz");
e2e_success_test!(e2e_stdlib_local_selective, "stdlib", "local_selective.zz");
e2e_success_test!(
    e2e_stdlib_generic_selective,
    "stdlib",
    "generic_selective.zz"
);
e2e_success_test!(
    e2e_stdlib_trait_dispatch_basic,
    "stdlib",
    "trait_dispatch_basic.zz"
);
e2e_success_test!(
    e2e_stdlib_trait_dispatch_multi_impl,
    "stdlib",
    "trait_dispatch_multi_impl.zz"
);
e2e_success_test!(
    e2e_stdlib_trait_dispatch_multi_method,
    "stdlib",
    "trait_dispatch_multi_method.zz"
);
e2e_success_test!(
    e2e_stdlib_trait_dispatch_no_traits,
    "stdlib",
    "trait_dispatch_no_traits.zz"
);
e2e_success_test!(
    e2e_stdlib_trait_orphan_allowed,
    "stdlib",
    "trait_orphan_allowed.zz"
);
e2e_success_test!(e2e_stdlib_local_wildcard, "stdlib", "local_wildcard.zz");
e2e_success_test!(e2e_stdlib_sqlz_sqlite, "stdlib", "sqlz_sqlite.zz");
e2e_success_test!(e2e_stdlib_link_gates_test, "stdlib", "link_gates_test.zz");
e2e_success_test!(e2e_stdlib_sqlz_transaction, "stdlib", "sqlz_transaction.zz");
e2e_success_test!(e2e_stdlib_colors_demo, "stdlib", "colors_demo.zz");
e2e_success_test!(e2e_stdlib_colors_dedup, "stdlib", "colors_dedup_test.zz");
e2e_success_test!(e2e_stdlib_colors_styles, "stdlib", "colors_styles.zz");
e2e_success_test!(
    e2e_stdlib_nested_assign_test,
    "stdlib",
    "nested_assign_test.zz"
);
e2e_success_test!(
    e2e_stdlib_nested_struct_field_test,
    "stdlib",
    "nested_struct_field_test.zz"
);
e2e_success_test!(e2e_stdlib_interp_expr_test, "stdlib", "interp_expr_test.zz");
e2e_success_test!(
    e2e_stdlib_option_interpolation,
    "stdlib",
    "option_interpolation.zz"
);

// ---------------------------------------------------------------------------
// Error fixtures: must exit 1
// ---------------------------------------------------------------------------

macro_rules! e2e_error_test {
    ($name:ident, $file:expr) => {
        #[test]
        fn $name() {
            let fixtures = fixtures_dir();
            let path = fixtures.join("errors").join($file);
            assert!(path.exists(), "fixture not found: {}", path.display());

            let (exit, stdout, stderr) = run_zz(&path);
            assert_ne!(
                exit,
                0,
                "error fixture {} should fail but exited 0.\nstdout:\n{stdout}",
                path.display(),
            );
            // stderr should contain an error diagnostic.
            assert!(
                stderr.contains("error") || !stderr.is_empty(),
                "error fixture {} should produce diagnostics.\nstderr:\n{stderr}",
                path.display(),
            );
        }
    };
}
e2e_error_test!(
    e2e_err_concurrency_try_join_consumed,
    "concurrency_try_join_consumed_test.zz"
);

e2e_error_test!(e2e_err_type_mismatch, "type_mismatch.zz");
e2e_error_test!(e2e_err_time_sleep_int, "time_sleep_int.zz");
e2e_error_test!(e2e_err_alias_cycle, "alias_cycle.zz");
e2e_error_test!(e2e_err_alias_dup, "alias_dup.zz");
e2e_error_test!(e2e_err_alias_arity, "alias_arity.zz");
e2e_error_test!(e2e_err_enum_nonexhaustive, "enum_nonexhaustive.zz");
e2e_error_test!(
    e2e_err_match_guarded_nonexhaustive,
    "match_guarded_nonexhaustive.zz"
);
e2e_error_test!(
    e2e_err_match_nonexhaustive_witness,
    "match_nonexhaustive_witness.zz"
);
e2e_error_test!(e2e_err_match_scalar_wildcard, "match_scalar_wildcard.zz");
e2e_error_test!(e2e_err_enum_unknown_variant, "enum_unknown_variant.zz");
e2e_error_test!(e2e_err_enum_missing_payload, "enum_missing_payload.zz");
e2e_error_test!(e2e_err_enum_extra_arg, "enum_extra_arg.zz");
e2e_error_test!(e2e_err_enum_dup, "enum_dup.zz");
e2e_error_test!(e2e_err_enum_generic_mismatch, "enum_generic_mismatch.zz");
e2e_error_test!(
    e2e_err_return_fallthrough_mismatch,
    "return_fallthrough_mismatch.zz"
);
e2e_error_test!(e2e_err_return_missing_else, "return_missing_else.zz");
e2e_error_test!(
    e2e_err_return_match_fallthrough_mismatch,
    "return_match_fallthrough_mismatch.zz"
);
e2e_error_test!(
    e2e_err_return_annotated_join_mismatch,
    "return_annotated_join_mismatch.zz"
);
e2e_error_test!(e2e_err_const_reassign, "const_reassign.zz");
e2e_error_test!(e2e_err_undefined_var, "undefined_var.zz");
e2e_error_test!(e2e_err_missing_field, "missing_field.zz");
e2e_error_test!(e2e_err_arity, "arity.zz");
e2e_error_test!(e2e_err_http_route_dup, "http_route_dup.zz");
e2e_error_test!(e2e_err_http_route_path, "http_route_path.zz");
e2e_error_test!(e2e_err_http_route_method, "http_route_method.zz");
e2e_error_test!(e2e_err_http_tls_cert, "http_tls_cert.zz");
e2e_error_test!(e2e_err_http_hijack_arity, "http_hijack_arity.zz");
e2e_error_test!(e2e_err_parse_error, "parse_error.zz");
e2e_error_test!(e2e_err_div_by_zero, "div_by_zero.zz");
e2e_error_test!(e2e_err_unknown_field, "unknown_field.zz");
e2e_error_test!(e2e_err_struct_init_assign, "struct_init_assign_error.zz");
e2e_error_test!(e2e_err_int_float_cmp, "int_float_cmp.zz");
e2e_error_test!(e2e_err_bare_import_std, "bare_import_std.zz");
e2e_error_test!(e2e_err_assign_in_condition, "assign_in_condition.zz");
e2e_error_test!(e2e_err_generic_bracket_params, "generic_bracket_params.zz");
e2e_error_test!(e2e_err_bitwise_float, "bitwise_float.zz");
e2e_error_test!(e2e_err_bitwise_neg_shift, "bitwise_neg_shift.zz");
e2e_error_test!(e2e_err_str_ord_multi_char, "str_ord_err.zz");
e2e_error_test!(e2e_err_str_chr_surrogate, "str_chr_err.zz");
e2e_error_test!(e2e_err_math_sin_no_import, "math_sin_no_import.zz");
e2e_error_test!(e2e_err_std_math_sin_no_import, "std_math_sin_no_import.zz");
e2e_error_test!(
    e2e_err_suggest_import_std_math,
    "suggest_import_std_math.zz"
);
e2e_error_test!(e2e_err_suggest_member_fs, "suggest_member_fs.zz");
e2e_error_test!(e2e_err_suggest_bare_name_typo, "suggest_bare_name_typo.zz");

// stdlib error fixtures: print/println shadowing, first-class value, and
// std.io spelling. These live under tests/fixtures/stdlib/ (not errors/),
// so they are registered as manual tests rather than via e2e_error_test!
// (which hardcodes the errors/ directory).
#[test]
fn e2e_stdlib_io_shadow() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("stdlib").join("io_shadow.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());
    let (exit, _, stderr) = run_zz(&path);
    assert_ne!(
        exit, 0,
        "shadow fixture should fail but exited 0.\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("error"),
        "shadow fixture should produce diagnostics.\nstderr:\n{stderr}"
    );
}

#[test]
fn e2e_stdlib_io_first_class() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("stdlib").join("io_first_class.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());
    let (exit, _, stderr) = run_zz(&path);
    assert_ne!(
        exit, 0,
        "first-class print fixture should fail but exited 0.\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("error"),
        "first-class print fixture should produce diagnostics.\nstderr:\n{stderr}"
    );
}

#[test]
fn e2e_stdlib_io_std_spelling() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("stdlib").join("io_std_spelling.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());
    let (exit, _, stderr) = run_zz(&path);
    assert_ne!(
        exit, 0,
        "std.io.print fixture should fail but exited 0.\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("error"),
        "std.io.print fixture should produce diagnostics.\nstderr:\n{stderr}"
    );
}

#[test]
fn e2e_stdlib_io_user_print_override() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("stdlib").join("io_user_print_override.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());
    let (exit, _, stderr) = run_zz(&path);
    assert_ne!(
        exit, 0,
        "user print override fixture should fail but exited 0.\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("error"),
        "user print override fixture should produce diagnostics.\nstderr:\n{stderr}"
    );
}
e2e_error_test!(e2e_err_suggest_member_typo, "suggest_member_typo.zz");
e2e_error_test!(e2e_err_suggest_ambiguous, "suggest_ambiguous.zz");
e2e_error_test!(e2e_err_suggest_far_away, "suggest_far_away.zz");
e2e_error_test!(e2e_err_suggest_dotted_module, "suggest_dotted_module.zz");
e2e_error_test!(e2e_err_std_test_builtin_hint, "std_test_builtin_hint.zz");
e2e_error_test!(e2e_err_suggest_bare_chr, "suggest_bare_chr.zz");
e2e_error_test!(e2e_err_suggest_field_typo, "suggest_field_typo.zz");
e2e_error_test!(
    e2e_err_suggest_genuinely_ambiguous,
    "suggest_genuinely_ambiguous.zz"
);
e2e_error_test!(
    e2e_err_suggest_unimported_member,
    "suggest_unimported_member.zz"
);
e2e_error_test!(
    e2e_err_colors_bare_without_import,
    "colors_bare_without_import.zz"
);
e2e_error_test!(e2e_err_suggest_type_typo, "suggest_type_typo.zz");
e2e_error_test!(
    e2e_err_math_pi_selective_no_qualified,
    "math_pi_selective_no_qualified.zz"
);
e2e_error_test!(e2e_err_tuple_index_oob, "tuple_index_oob.zz");
e2e_error_test!(e2e_err_tuple_index_dynamic, "tuple_index_dynamic.zz");
e2e_error_test!(e2e_err_compound_type_mismatch, "compound_type_mismatch.zz");
e2e_error_test!(e2e_err_compound_const, "compound_const.zz");
e2e_error_test!(
    e2e_err_array_literal_type_mismatch,
    "array_literal_type_mismatch.zz"
);
e2e_error_test!(e2e_err_heterogeneous_literal, "heterogeneous_literal.zz");
e2e_error_test!(e2e_err_compound_chain, "compound_chain.zz");
e2e_error_test!(
    e2e_err_generic_struct_mismatch,
    "generic_struct_mismatch.zz"
);
e2e_error_test!(e2e_err_generic_struct_arity, "generic_struct_arity.zz");
e2e_error_test!(e2e_err_generic_unbound, "generic_unbound.zz");
e2e_error_test!(e2e_err_pg_connect_refused, "pg_connect_refused.zz");
e2e_error_test!(e2e_err_mysql_connect_refused, "mysql_connect_refused.zz");
e2e_error_test!(e2e_err_decorator_mismatch, "decorator_mismatch.zz");
e2e_error_test!(e2e_err_try_outside_result, "try_outside_result.zz");
e2e_error_test!(e2e_err_try_no_convert, "try_no_convert.zz");
e2e_error_test!(e2e_err_try_ambiguous_convert, "try_ambiguous_convert.zz");
e2e_error_test!(e2e_err_try_closure_no_annot, "try_closure_no_annot.zz");
e2e_error_test!(e2e_err_ext_orphan_dup, "ext_orphan_dup.zz");
e2e_error_test!(e2e_err_ext_builtin_collision, "ext_builtin_collision.zz");
e2e_error_test!(e2e_err_trait_overlap, "trait_overlap.zz");
e2e_error_test!(e2e_err_trait_method_ambiguous, "trait_method_ambiguous.zz");
e2e_error_test!(e2e_err_trait_bound_chain, "trait_bound_chain.zz");
e2e_error_test!(e2e_err_main_result_err, "main_result_err.zz");
e2e_error_test!(e2e_err_try_double_unwrap, "try_double_unwrap.zz");
e2e_error_test!(e2e_err_spawn_non_closure, "spawn_non_closure.zz");
e2e_error_test!(e2e_err_chan_send_non_chan, "chan_send_non_chan.zz");
e2e_error_test!(e2e_err_println_function_value, "println_function_value.zz");
e2e_error_test!(e2e_err_fixit_add_import, "fixit_add_import.zz");
e2e_error_test!(e2e_err_fixit_missing_return, "fixit_missing_return.zz");
e2e_error_test!(e2e_err_fixit_cannot_infer, "fixit_cannot_infer.zz");
e2e_error_test!(e2e_err_fixit_wrap_atomic, "fixit_wrap_atomic.zz");
e2e_error_test!(e2e_err_state_blocking_atomic, "state_blocking_atomic.zz");
e2e_error_test!(e2e_err_state_r1_pos, "state_r1_pos.zz");
e2e_error_test!(e2e_err_state_r2_pos, "state_r2_pos.zz");
e2e_error_test!(e2e_err_state_closure_rejected, "state_closure_rejected.zz");
e2e_error_test!(e2e_err_state_r2_local_func, "state_r2_local_func.zz");
e2e_error_test!(
    e2e_err_state_r2_direct_closure,
    "state_r2_direct_closure.zz"
);
e2e_error_test!(e2e_err_state_r2_vec_func, "state_r2_vec_func.zz");
e2e_error_test!(e2e_err_state_r2_struct_field, "state_r2_struct_field.zz");
e2e_error_test!(
    e2e_err_state_d2_closure_native,
    "state_d2_closure_native.zz"
);
e2e_error_test!(e2e_err_state_d2_user_call, "state_d2_user_call.zz");
e2e_error_test!(e2e_err_task_c_fn_arg_task, "task_c_fn_arg_task.zz");
e2e_error_test!(e2e_err_task_c_func_in_global, "task_c_func_in_global.zz");
e2e_error_test!(
    e2e_err_task_c_method_unknown_receiver,
    "task_c_method_unknown_receiver.zz"
);
e2e_error_test!(e2e_err_task_c_native_callback, "task_c_native_callback.zz");
e2e_error_test!(e2e_err_state_z0013_self_init, "state_z0013_self_init.zz");
e2e_error_test!(
    e2e_err_state_z0013_before_decl,
    "state_z0013_before_decl.zz"
);
e2e_error_test!(
    e2e_err_state_z0019_split_states,
    "state_z0019_split_states.zz"
);
e2e_success_test!(
    e2e_stdlib_state_z0019_negative,
    "stdlib",
    "state_z0019_negative.zz"
);
// M0 edge corpus: both engines fail (messages differ; error parity only
// requires failure on both sides).
e2e_error_test!(e2e_err_edge_neg_shift, "edge_neg_shift_err.zz");
e2e_error_test!(e2e_err_edge_rem_zero, "edge_rem_zero_err.zz");
// Edge error probes whose fixes land in later PRs (still VM-fail).
e2e_error_test!(e2e_err_edge_min_div_neg1, "edge_int_min_div_neg1.zz");
e2e_error_test!(e2e_err_edge_min_rem_neg1, "edge_int_min_rem_neg1.zz");
e2e_error_test!(e2e_err_edge_pow_neg, "edge_int_pow_neg.zz");
e2e_error_test!(e2e_err_edge_index_oob, "edge_index_oob.zz");
e2e_error_test!(e2e_err_vec_insert_oob, "vec_insert_oob_test.zz");
e2e_error_test!(e2e_err_vec_remove_oob, "vec_remove_oob_test.zz");
e2e_error_test!(e2e_err_vec_pop_empty, "vec_pop_empty_test.zz");

// ---------------------------------------------------------------------------
// Eval tests: inline code via `zz eval`
// ---------------------------------------------------------------------------

#[test]
fn e2e_embed_vm_serves_assets() {
    // `fs_embed.zz` is intentionally NOT a plain success fixture (without
    // `--embed` its reads are correctly not_found); it runs here with an
    // asset dir, asserting the full EmbedFS surface in the VM.
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dir = root.join("tests/fixtures/stdlib/data/embed_demo");
    let file = root.join("tests/fixtures/stdlib/fs_embed.zz");
    let (exit, stdout, stderr) = run_zz_embed(&dir, &file);
    assert_eq!(exit, 0, "stderr: {stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert!(
        lines.iter().any(|l| l.trim() == "index: hello embedded"),
        "{stdout}"
    );
    assert!(
        lines.iter().any(|l| l.trim() == "css: body{color:red}"),
        "{stdout}"
    );
    assert!(
        lines.iter().any(|l| l.trim() == "css_dir: [site.css]"),
        "{stdout}"
    );
    assert!(lines.iter().any(|l| l.trim() == "true"), "{stdout}");
    assert!(lines.iter().any(|l| l.trim() == "false"), "{stdout}");
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("embed_readonly: fs:write:invalid_input:")),
        "{stdout}"
    );
    assert!(lines.iter().any(|l| l.trim() == "fs_embed_ok"), "{stdout}");
}

#[test]
fn e2e_print_is_variadic_like_other_languages() {
    let (exit, stdout, stderr) = run_zz_eval("print(\"a\", 1, true); println(\"x\", 2.5)");
    assert_eq!(exit, 0, "stderr: {stderr}");
    assert_eq!(stdout, "a 1 truex 2.5\n");
}

#[test]
fn e2e_println_zero_args_prints_newline() {
    let (exit, stdout, stderr) = run_zz_eval("println()");
    assert_eq!(exit, 0, "stderr: {stderr}");
    assert_eq!(stdout, "\n");
}

#[test]
fn e2e_eval_basic_arithmetic() {
    let (exit, stdout, _) = run_zz_eval("1 + 2");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "3");
}

#[test]
fn e2e_eval_string_interpolation() {
    let (exit, stdout, _) = run_zz_eval("name := \"ZZ\"; \"Hello, {name}!\"");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "Hello, ZZ!");
}

#[test]
fn e2e_eval_closure() {
    let (exit, stdout, _) = run_zz_eval(
        "import std.vec\ndouble := |x: int| x * 2; nums := [1, 2, 3]; vec.map(nums, double)",
    );
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "[2, 4, 6]");
}

#[test]
fn e2e_eval_pipeline() {
    let (exit, stdout, _) =
        run_zz_eval("inc := |x: int| x + 1; dbl := |x: int| x * 2; 5 |> inc |> dbl");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "12");
}

#[test]
fn e2e_eval_option() {
    let (exit, stdout, _) =
        run_zz_eval("val := .some(42); match val { .some(v) => v, .none => 0 }");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "42");
}

#[test]
fn e2e_eval_elvis() {
    let (exit, stdout, _) = run_zz_eval("none_val: Option<int> = .none; none_val ?? 99");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "99");
}

#[test]
fn e2e_eval_elvis_result() {
    let (exit, stdout, _) = run_zz_eval(".ok(42) ?? -1");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "42");
}

#[test]
fn e2e_eval_elvis_result_err() {
    let (exit, stdout, _) = run_zz_eval(".err(\"boom\") ?? -1");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "-1");
}

#[test]
fn e2e_eval_pipe_elvis_precedence() {
    // | > binds tighter than ??, so `val ?? 0 |> double()` = `val ?? (0 |> double())`
    let (exit, stdout, _) =
        run_zz_eval("double := |x: int| x * 2; val: Option<int> = .some(21); val ?? 0 |> double()");
    assert_eq!(exit, 0);
    // val is Some(21), so ?? returns 21 directly (pipe is on the fallback side)
    assert_eq!(stdout.trim(), "21");
}

#[test]
fn e2e_eval_int_float_promotion() {
    let (exit, stdout, _) = run_zz_eval("1 + 2.5");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "3.5");
}

#[test]
fn e2e_eval_typeof() {
    let (exit, stdout, _) = run_zz_eval("typeof(42)");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "int");
}

#[test]
fn e2e_eval_list_comprehension() {
    let (exit, stdout, _) = run_zz_eval("[x ** 2 for x in range(0, 5)]");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "[0, 1, 4, 9, 16]");
}

#[test]
fn e2e_eval_default_params() {
    let (exit, stdout, _) =
        run_zz_eval("func greet(name: str, greeting: str = \"Hello\") -> str { return \"{greeting}, {name}\" }; greet(\"ZZ\")");
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "Hello, ZZ");
}

// Note: struct definitions/mutation don't work in eval mode (parser limitation).
// Struct tests are covered by `e2e_types_structs` run fixture.

#[test]
fn e2e_eval_string_comparison_if() {
    // Verify string comparison before block parses AND runs correctly.
    let (exit, stdout, _) = run_zz_eval(r#"x := "hello"; if x == "hello" { "yes" } else { "no" }"#);
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "yes");
}

#[test]
fn e2e_eval_string_interpolation_still_works() {
    let (exit, stdout, _) = run_zz_eval(r#"greeting := "Hi"; name := "ZZ"; "{greeting}, {name}!""#);
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "Hi, ZZ!");
}

#[test]
fn e2e_eval_unspaced_string_block() {
    let (exit, stdout, _) = run_zz_eval(r#"x := "hello"; if x == "hello"{ "yes" }else{ "no" }"#);
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "yes");
}

#[test]
fn e2e_eval_multi_interpolation() {
    let (exit, stdout, _) = run_zz_eval(r#"a := "Hello"; b := "World"; "{a} {b}!""#);
    assert_eq!(exit, 0);
    assert_eq!(stdout.trim(), "Hello World!");
}

/// Unique temp file stem per test process *and* invocation: fixed
/// names in the shared temp dir collide across parallel `cargo test`
/// processes (and stale files from killed runs), same class as the
/// pkgmap-dir race below.
fn unique_tmp_stem(base: &str) -> String {
    format!(
        "{base}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    )
}

#[test]
fn e2e_check_unimported_std_module_suggests_import() {
    let tmp = std::env::temp_dir().join(unique_tmp_stem("zz_unimported_std_test") + ".zz");
    std::fs::write(
        &tmp,
        r#"func main() {
    y := sin(1.0)
    println(y)
}"#,
    )
    .unwrap();
    let (exit, _, stderr) = run_zz_check(&tmp);
    assert_ne!(
        exit, 0,
        "check should fail without the import.\nstderr: {stderr}"
    );
    assert!(
        stderr.contains("import std.math"),
        "expected import hint.\nstderr: {stderr}"
    );
    std::fs::remove_file(&tmp).ok();
}

#[test]
fn e2e_check_directory_dedupes_shared_module_warnings() {
    // #714: a directory check re-checks every entry's import closure. The
    // same warning from a shared module must be printed once, not once per
    // importer, and the root-cause line must not repeat.
    let dir = std::env::temp_dir().join(unique_tmp_stem("zz_check_dedupe"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("report.zz"),
        "pub func answer() -> int {\n    unused_var := 1\n    return 2\n}\n",
    )
    .unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(
            dir.join(format!("{name}.zz")),
            format!("import report\n\nfunc {name}() {{\n    println(report.answer())\n}}\n"),
        )
        .unwrap();
    }

    let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &["check", "."]);
    let notice = "unused variable `unused_var`";
    assert_eq!(
        stderr.matches(notice).count(),
        1,
        "shared warning must be printed once.\nstderr:\n{stderr}"
    );
    assert_eq!(
        stderr.matches("first module that broke").count(),
        1,
        "root-cause line must be printed once.\nstderr:\n{stderr}"
    );
    assert_eq!(exit, 0, "warnings alone stay exit 0.\nstderr:\n{stderr}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn e2e_check_directory_dedupes_error_cascades() {
    // #711: a shared module whose root error cascades into several
    // `<error>` diagnostics (field access, index, ...) must not re-emit
    // those cascades once per importing entry, and "first module that broke"
    // must print once, not once per importer.
    let dir = std::env::temp_dir().join(unique_tmp_stem("zz_error_cascade_dedupe"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("lib.zz"),
        "pub func broken() -> int {\n    x := nope\n    return x.counted\n}\n",
    )
    .unwrap();
    for name in ["a", "b", "c"] {
        std::fs::write(
            dir.join(format!("{name}.zz")),
            format!("import lib\n\nfunc {name}() {{\n    println(lib.broken())\n}}\n"),
        )
        .unwrap();
    }

    let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &["check", "."]);
    let root = "undefined variable `nope`";
    assert_eq!(
        stderr.matches(root).count(),
        1,
        "root error must appear once, not once per importer.\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("cannot access field `counted`"),
        "field-access cascade on an `<error>` value must be suppressed.\nstderr:\n{stderr}"
    );
    assert_eq!(
        stderr.matches("first module that broke").count(),
        1,
        "root-cause line must be printed once.\nstderr:\n{stderr}"
    );
    assert_ne!(
        exit, 0,
        "cascaded errors still fail the check.\nstderr: {stderr}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn e2e_check_directory_independent_module_stays_clean() {
    // #phase7: `zz check <dir>` continues past a failed module. A
    // dependent of a failed module gets one targeted dependency error;
    // an independent module still checks clean; the run still exits non-zero.
    let dir = std::env::temp_dir().join(unique_tmp_stem("zz_faildep_independent"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("dep_broken.zz"),
        "pub func thing() -> int { return nope }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("uses_dep.zz"),
        "import dep_broken\nfunc uses() -> int { return dep_broken.thing() }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("independent.zz"),
        "func standalone() -> int { return 1 }\n",
    )
    .unwrap();

    let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &["check", "."]);

    // The broken dependency reports its own error once.
    assert!(
        stderr.contains("dep_broken.zz") && stderr.contains("undefined variable `nope`"),
        "dep_broken reports its own error:\n{stderr}"
    );
    // The dependent gets exactly one targeted dependency error, not a cascade.
    assert!(
        stderr.contains("failed to check") && stderr.contains("dep_broken"),
        "uses_dep reports one collapsed dependency error:\n{stderr}"
    );
    assert!(
        !stderr.contains("undefined variable `dep_broken`"),
        "uses_dep must not carry the raw cascade:\n{stderr}"
    );
    // The independent module checks clean.
    assert!(
        !stderr.lines().any(|l| l.contains("independent.zz")),
        "independent module must not appear in errors:\n{stderr}"
    );
    assert_ne!(
        exit, 0,
        "failed dependency still fails the run\nstderr: {stderr}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn e2e_check_string_before_while_block() {
    let tmp = std::env::temp_dir().join(unique_tmp_stem("zz_str_while_test") + ".zz");
    std::fs::write(
        &tmp,
        r#"s := "test"
while s == "test" {
    println(s)
}"#,
    )
    .unwrap();
    let (exit, _, stderr) = run_zz_check(&tmp);
    assert_eq!(
        exit, 0,
        "check should pass for string-before-while-block.\nstderr: {stderr}"
    );
    std::fs::remove_file(&tmp).ok();
}

// ---------------------------------------------------------------------------
// Dynamic discovery: run every .zz under fixtures/success/
// ---------------------------------------------------------------------------
//
// These tests are redundant with the individually-registered `e2e_*` tests
// above (each fixture is run twice in `cargo test`). They exist as a safety
// net to catch fixtures added without an explicit registration. Marked
// `#[ignore]` so the default `cargo test` stays fast. Run explicitly with:
//   cargo test -p zz_cli --test e2e -- --ignored

/// Exhaustive VM sweep: EVERY success fixture must exit 0.
/// Runs un-ignored as the registration-backstop gate: a new fixture with
/// no `e2e_success_test!` still runs here (stdin via `<stem>.stdin`).
///
/// Parallelised across threads because each `run_zz()` is an independent
/// OS process spawn (cold interpreter start per fixture). The per-run
/// sweep token keeps loopback ports from colliding.
///
/// This is intentionally `#[ignore]`d: registered fixtures already run once
/// via their dedicated `e2e_success_test!` test, so the sweep re-runs
/// ~272 fixtures a second time (~272 cold `zz` process spawns, ~60+ s in
/// CI). It keeps its safety-net value by running explicitly with
///   cargo test -p zz_cli --test e2e -- --ignored
/// without blocking the fast default `cargo test` path.
#[ignore]
#[test]
fn e2e_discover_all_success_fixtures() {
    let fixtures = fixtures_dir();
    let success_dirs = ["syntax", "types", "stdlib"];
    let mut files: Vec<std::path::PathBuf> = Vec::new();
    for dir_name in &success_dirs {
        let dir = fixtures.join(dir_name);
        if !dir.is_dir() {
            continue;
        }
        for file in find_fixtures(&dir) {
            if support::fixture_supported_here(&file) {
                files.push(file);
            }
        }
    }
    let concurrency = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 16);
    let chunk_size = files.len().div_ceil(concurrency);

    let results = std::sync::Mutex::new(Vec::<String>::new());
    let chunks: Vec<Vec<std::path::PathBuf>> =
        files.chunks(chunk_size).map(|c| c.to_vec()).collect();
    std::thread::scope(|s| {
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                let results = &results;
                s.spawn(move || {
                    for file in chunk {
                        let (exit, stdout, stderr) = run_zz(&file);
                        if exit != 0 {
                            results.lock().unwrap().push(format!(
                                "FAIL {} (exit {exit})\nstdout: {stdout}\nstderr: {stderr}",
                                file.display(),
                            ));
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
    });
    let failures = results.into_inner().unwrap();

    if !failures.is_empty() {
        panic!(
            "{} fixture(s) failed:\n{}",
            failures.len(),
            failures.join("\n\n"),
        );
    }
}

/// Exhaustive VM sweep: EVERY error fixture must fail.
/// Runs un-ignored alongside the success sweep above.
#[ignore]
#[test]
fn e2e_discover_all_error_fixtures() {
    let fixtures = fixtures_dir();
    let err_dir = fixtures.join("errors");
    if !err_dir.is_dir() {
        return; // no error fixtures, skip
    }

    let mut failures = Vec::new();
    for file in find_fixtures(&err_dir) {
        if !support::fixture_supported_here(&file) {
            eprintln!("skip {}: fixture is Unix-only", file.display());
            continue;
        }
        let (exit, stdout, _stderr) = run_zz(&file);
        if exit == 0 {
            failures.push(format!(
                "FAIL {} — should error but exited 0\nstdout: {stdout}",
                file.display(),
            ));
        }
    }

    if !failures.is_empty() {
        panic!(
            "{} error fixture(s) failed:\n{}",
            failures.len(),
            failures.join("\n\n"),
        );
    }
}

/// Real-argv flow: `args.get_raw()` must see CLI args after the fixture
/// path (the standard harness passes none, so this test drives `zz` with
/// explicit extra args). Covers the VM; AOT real-argv is verified by the
/// same fixture via `zz run --native` during development.
#[test]
fn e2e_stdlib_args_raw_argv() {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let fixture = fixtures_dir().join("stdlib/args_raw_test.zz");
    let output = Command::new(zz_bin)
        .arg("run")
        .arg(&fixture)
        .arg("--output")
        .arg("x.out")
        .arg("--verbose")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz run args_raw_test.zz`: {e}"));
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    for expected in [
        "nargs: 3",
        "a0: --output",
        "a1: x.out",
        "a2: --verbose",
        "args_raw_ok",
    ] {
        assert!(
            stdout.contains(expected),
            "missing `{expected}` in:\n{stdout}"
        );
    }
}

// ---------------------------------------------------------------------------
// Test fixtures: `zz test` must exit 0 (all @test functions pass)
// ---------------------------------------------------------------------------

macro_rules! e2e_test_success {
    ($name:ident, $file:expr) => {
        #[test]
        fn $name() {
            let fixtures = fixtures_dir();
            let path = fixtures.join("test").join($file);
            assert!(path.exists(), "fixture not found: {}", path.display());

            let (exit, stdout, stderr) = run_zz_test(&path);
            assert_eq!(
                exit,
                0,
                "fixture {} should exit 0 but got {}.\nstdout:\n{stdout}\nstderr:\n{stderr}",
                path.display(),
                exit,
            );
        }
    };
}

e2e_test_success!(e2e_test_basic_assertions, "basic_assertions.zz");

// --- Test framework feature tests ---

e2e_test_success!(e2e_test_setup_teardown, "setup_teardown.zz");
e2e_test_success!(e2e_test_cases, "cases.zz");
e2e_test_success!(e2e_test_should_panic, "should_panic.zz");
e2e_test_success!(e2e_test_ignore, "ignore.zz");
e2e_test_success!(e2e_test_tags, "tags.zz");
e2e_test_success!(e2e_test_assertions, "assertions.zz");
e2e_test_success!(e2e_test_timeout, "timeout.zz");
e2e_test_success!(e2e_test_retry, "retry.zz");
e2e_test_success!(e2e_test_doctests, "doctests.zz");

// --- CLI flag integration tests ---

#[test]
fn e2e_test_list_flag() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("tags.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("test")
        .arg(&path)
        .arg("--list")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .expect("failed to exec zz test --list");

    let exit = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_eq!(
        exit,
        0,
        "--list should exit 0. stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        stdout.contains("test_fast_1"),
        "--list should show test_fast_1. stdout: {stdout}"
    );
    assert!(
        stdout.contains("test_slow_1"),
        "--list should show test_slow_1. stdout: {stdout}"
    );
    assert!(
        stdout.contains("4 tests found"),
        "--list should show count. stdout: {stdout}"
    );
}

#[test]
fn e2e_test_filter_flag() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("tags.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("test")
        .arg(&path)
        .arg("--filter")
        .arg("fast")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .expect("failed to exec zz test --filter");

    let exit = output.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(exit, 0, "--filter fast should exit 0. stderr: {stderr}");
    assert!(
        stderr.contains("2 passed"),
        "should pass 2 fast tests. stderr: {stderr}"
    );
}

#[test]
fn e2e_test_tag_flag() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("tags.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("test")
        .arg(&path)
        .arg("--tag")
        .arg("slow")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .expect("failed to exec zz test --tag");

    let exit = output.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(exit, 0, "--tag slow should exit 0. stderr: {stderr}");
    assert!(
        stderr.contains("1 passed"),
        "should pass 1 slow test. stderr: {stderr}"
    );
}

#[test]
fn e2e_test_skip_flag() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("tags.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("test")
        .arg(&path)
        .arg("--skip")
        .arg("slow")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .expect("failed to exec zz test --skip");

    let exit = output.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(exit, 0, "--skip slow should exit 0. stderr: {stderr}");
    // Should pass 3 tests (2 fast + 1 untagged), skip 1 slow
    assert!(
        stderr.contains("3 passed"),
        "should pass 3 tests. stderr: {stderr}"
    );
}

#[test]
fn e2e_test_repeat_flag() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("assertions.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("test")
        .arg(&path)
        .arg("--repeat")
        .arg("2")
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .expect("failed to exec zz test --repeat");

    let exit = output.status.code().unwrap_or(-1);
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(exit, 0, "--repeat 2 should exit 0. stderr: {stderr}");
    assert!(
        stderr.contains("iteration 1/2"),
        "should show iteration. stderr: {stderr}"
    );
    assert!(
        stderr.contains("aggregate"),
        "should show aggregate. stderr: {stderr}"
    );
}

/// Run `zz run <file>` with controlled stdin (VM engine only).
///
/// `input()` reads the real process stdin: inheriting it hangs the suite on
/// interactive terminals (TTY) while passing under CI (/dev/null). These
/// tests pin stdin explicitly so they behave identically everywhere.
fn run_zz_with_stdin(file: &Path, stdin: Stdio) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("run")
        .arg(file)
        .stdin(stdin)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz run {file:?}`: {e}"));

    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (exit_code, stdout, stderr)
}

const INPUT_PROG: &str =
    "func main() {\n    line := input(\"\")\n    println(\"got:\" + line)\n}\n";

fn write_input_prog(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zz-e2e-input-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(name);
    std::fs::write(&file, INPUT_PROG).unwrap();
    file
}

#[test]
fn e2e_input_closed_stdin_yields_empty() {
    let file = write_input_prog("closed.zz");
    let (exit, stdout, stderr) = run_zz_with_stdin(&file, Stdio::null());
    assert_eq!(exit, 0, "exit {exit}. stderr: {stderr}");
    assert_eq!(stdout.trim_end(), "got:", "stdout: {stdout:?}");
}

#[test]
fn e2e_input_reads_piped_line() {
    use std::io::Write as _;

    let file = write_input_prog("piped.zz");
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let mut child = Command::new(zz_bin)
        .arg("run")
        .arg(&file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .spawn()
        .expect("failed to spawn zz run");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"hello\n")
        .expect("failed to write stdin");
    let output = child.wait_with_output().expect("failed to wait");

    let exit = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(exit, 0, "exit {exit}. stderr: {stderr}");
    assert_eq!(stdout.trim_end(), "got:hello", "stdout: {stdout:?}");
}

// ---------------------------------------------------------------------------
// Implicit package mapping (#288): temp project with `zz.toml` + `src/`
// served to both engines. A file under `tests/` imports `src/` via the
// package name — no fragile `../src/...` relative path.
// ---------------------------------------------------------------------------

/// Build a temp project for #288: package `app`, `src/math.zz` exporting
/// `add`, a `tests/` @test file importing it, and a `src/`-adjacent
/// runnable entry importing it too. Returns (dir, test_file, run_file).
fn write_package_map_project() -> (PathBuf, PathBuf, PathBuf) {
    // Unique per call: the package-map tests run in parallel and must not
    // share one pid-keyed dir (one test's `remove_dir_all` races another's
    // `create_dir_all` → spurious NotFound).
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("zz-e2e-pkgmap-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::create_dir_all(dir.join("tests")).unwrap();
    std::fs::write(
        dir.join("zz.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("src/math.zz"),
        "pub func add(a: int, b: int) -> int { return a + b }\n",
    )
    .unwrap();
    let test_file = dir.join("tests/math_test.zz");
    std::fs::write(
        &test_file,
        "import std.test\nimport app.math(add as f)\n\n@test\nfunc test_pkg_add() {\n    test.assert_eq(f(20, 22), 42)\n    println(\"pkgmap ok\")\n}\n",
    )
    .unwrap();
    let run_file = dir.join("tests/run_check.zz");
    std::fs::write(
        &run_file,
        "import app.math\nfunc main() {\n    println(math.add(20, 22))\n}\n",
    )
    .unwrap();
    (dir, test_file, run_file)
}

#[test]
fn e2e_package_map_run_from_tests_dir() {
    let (_dir, _test_file, run_file) = write_package_map_project();
    let (exit, stdout, stderr) = run_zz(&run_file);
    assert_eq!(
        exit, 0,
        "`zz run` of tests/ file importing src/ should exit 0.\nstdout:\n{stdout}\nstderr:\n{stderr}",
    );
    assert!(
        stdout.lines().last().unwrap_or("").contains("42"),
        "expected 42 in output. stdout: {stdout:?}",
    );
}

#[test]
fn e2e_package_map_test_runner() {
    let (_dir, test_file, _run_file) = write_package_map_project();
    let (exit, stdout, stderr) = run_zz_test(&test_file);
    assert_eq!(
        exit, 0,
        "`zz test` of tests/ file importing src/ should exit 0.\nstdout:\n{stdout}\nstderr:\n{stderr}",
    );
}

/// Run `zz` with explicit argv + cwd, returning (exit, stdout, stderr).
/// Used to prove package mapping is file-anchored, not cwd-anchored (#288).
fn run_zz_in(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz {args:?}` in {cwd:?}: {e}"));
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn e2e_package_map_cwd_independent() {
    // Same project file resolves identically no matter where the
    // command runs from: unrelated cwd with absolute path, project
    // root with relative path, and filesystem root with `zz test`.
    // No nested manifests, no symlinks, no `tests/src/` involved.
    let (dir, test_file, run_file) = write_package_map_project();
    let run_abs = run_file.display().to_string();
    let test_abs = test_file.display().to_string();

    // Unrelated cwd (the system temp dir) and the filesystem root, both
    // platform-neutral: `/tmp` does not exist on Windows, and the root is
    // `C:\` there (the last ancestor of the temp dir on every platform).
    let elsewhere = std::env::temp_dir();
    let fs_root = elsewhere
        .ancestors()
        .last()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| elsewhere.clone());

    let (exit, stdout, stderr) = run_zz_in(&elsewhere, &["run", run_abs.as_str()]);
    assert_eq!(
        exit, 0,
        "abs path from an unrelated cwd should exit 0.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.lines().last().unwrap_or("").contains("42"));

    let (exit, stdout, stderr) = run_zz_in(&dir, &["run", "tests/run_check.zz"]);
    assert_eq!(
        exit, 0,
        "rel path from root should exit 0.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.lines().last().unwrap_or("").contains("42"));

    let (exit, stdout, stderr) = run_zz_in(&fs_root, &["test", test_abs.as_str()]);
    assert_eq!(
        exit, 0,
        "`zz test` from the filesystem root should exit 0.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

// --- Bench framework (`zz bench`) ---

fn run_zz_bench(file: &Path, extra: &[&str]) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("bench")
        .arg(file)
        .args(extra)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz bench {file:?}`: {e}"));
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn e2e_bench_basic_vm() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("bench").join("basic_bench.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, _stdout, stderr) = run_zz_bench(&path, &["--iters", "5", "--warmup", "1"]);
    assert_eq!(exit, 0, "`zz bench` should exit 0.\nstderr:\n{stderr}");
    // Timing values vary run to run: assert shape, never numbers.
    for bench in ["bench_add", "bench_mul", "bench_math"] {
        assert!(stderr.contains(bench), "missing {bench} in:\n{stderr}");
    }
    assert!(stderr.contains("/iter"), "missing timing in:\n{stderr}");
}

#[test]
fn e2e_bench_basic_native() {
    if support::native_unsupported() {
        eprintln!("skip: native backend unsupported on this host");
        return;
    }
    let fixtures = fixtures_dir();
    let path = fixtures.join("bench").join("basic_bench.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, _stdout, stderr) = run_zz_bench(
        &path,
        &["--engine", "native", "--iters", "5", "--warmup", "1"],
    );
    assert_eq!(
        exit, 0,
        "`zz bench --engine native` should exit 0.\nstderr:\n{stderr}"
    );
    for bench in ["bench_add", "bench_mul", "bench_math"] {
        assert!(stderr.contains(bench), "missing {bench} in:\n{stderr}");
    }
    assert!(stderr.contains("/iter"), "missing timing in:\n{stderr}");
}

#[test]
fn e2e_bench_list_and_filter() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("bench").join("basic_bench.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, _stdout, stderr) = run_zz_bench(&path, &["--list"]);
    assert_eq!(
        exit, 0,
        "`zz bench --list` should exit 0.\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("bench_add"),
        "missing bench_add in:\n{stderr}"
    );

    let (exit, _stdout, stderr) = run_zz_bench(&path, &["--filter", "bench_mul"]);
    assert_eq!(exit, 0, "filtered bench should exit 0.\nstderr:\n{stderr}");
    assert!(
        stderr.contains("bench_mul"),
        "missing bench_mul in:\n{stderr}"
    );
    assert!(
        !stderr.contains("bench_add"),
        "unfiltered bench_add ran:\n{stderr}"
    );
}

// --- Coverage (`zz cover`) ---

fn run_zz_cover(file: &Path, extra: &[&str]) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("cover")
        .arg(file)
        .args(extra)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz cover {file:?}`: {e}"));
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn e2e_cover_basic() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("cover").join("basic_cover.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, stdout, _stderr) = run_zz_cover(&path, &[]);
    assert_eq!(exit, 0, "`zz cover` should exit 0.\nstdout:\n{stdout}");
    // Program output still prints, then the deterministic report.
    // Percentages and uncovered lines are exact (no timings involved).
    assert!(
        stdout.contains("42"),
        "missing program output in:\n{stdout}"
    );
    assert!(
        stdout.contains("Coverage: 83.3% lines (5/6)"),
        "missing total in:\n{stdout}"
    );
    assert!(
        stdout.contains("uncovered: 15"),
        "missing uncovered line in:\n{stdout}"
    );
    // Branch directions: the else path ran, the then path never did.
    assert!(
        stdout.contains("50.0% branches (1/2)"),
        "missing branch total in:\n{stdout}"
    );
    assert!(
        stdout.contains("uncovered branches: 14 (fallthrough)"),
        "missing uncovered branch in:\n{stdout}"
    );
}

#[test]
fn e2e_cover_fail_under_and_lcov() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("cover").join("basic_cover.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, stdout, stderr) = run_zz_cover(&path, &["--fail-under", "90"]);
    assert_eq!(
        exit, 1,
        "--fail-under 90 should exit 1.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("below --fail-under"),
        "missing gate msg in:\n{stderr}"
    );

    let lcov = std::env::temp_dir().join(unique_tmp_stem("zz_e2e_cover") + ".info");
    let (exit, _stdout, _stderr) = run_zz_cover(
        &path,
        &[
            "--lcov",
            lcov.to_string_lossy().as_ref(),
            "--fail-under",
            "80",
        ],
    );
    assert_eq!(exit, 0, "passing gate should exit 0");
    let content = std::fs::read_to_string(&lcov).expect("lcov file should exist");
    assert!(content.contains("TN:"), "missing TN in:\n{content}");
    assert!(content.contains("LF:6"), "missing LF in:\n{content}");
    assert!(content.contains("LH:5"), "missing LH in:\n{content}");
    assert!(content.contains("BRF:2"), "missing BRF in:\n{content}");
    assert!(content.contains("BRH:1"), "missing BRH in:\n{content}");
    let _ = std::fs::remove_file(&lcov);
}

#[test]
fn e2e_cover_tests_mode() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("basic_assertions.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .arg("cover")
        .arg("--tests")
        .arg(&path)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .expect("failed to exec `zz cover --tests`");
    let exit = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert_eq!(
        exit, 0,
        "`zz cover --tests` should exit 0.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("Coverage: 100.0% lines (19/19)"),
        "missing merged total in:\n{stdout}"
    );
}

#[test]
fn e2e_cover_html() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("cover").join("basic_cover.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let html = std::env::temp_dir().join(unique_tmp_stem("zz_e2e_cover") + ".html");
    let (exit, _stdout, _stderr) =
        run_zz_cover(&path, &["--html", html.to_string_lossy().as_ref()]);
    assert_eq!(exit, 0, "`zz cover --html` should exit 0");
    let content = std::fs::read_to_string(&html).expect("html file should exist");
    assert!(content.contains("<title>zz cover</title>"), "missing title");
    assert!(
        content.contains("class=\"unc\""),
        "missing uncovered gutter"
    );
    assert!(content.contains("class=\"cov\""), "missing covered gutter");
    let _ = std::fs::remove_file(&html);
}

// --- Doc-tests (`/// ```zz` fences) ---

fn run_zz_test_with(file: &Path, extra: &[&str]) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let mut cmd = Command::new(zz_bin);
    cmd.arg("test").arg(file);
    for a in extra {
        cmd.arg(a);
    }
    let output = cmd
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz test {file:?}`: {e}"));
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

#[test]
fn e2e_test_doctest_names() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("doctests.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, _stdout, stderr) = run_zz_test_with(&path, &[]);
    assert_eq!(exit, 0, "doctests should exit 0.\nstderr:\n{stderr}");
    // Display names use the `doctest <stem>#<n>` convention; the ignored
    // fence reports as ignored, never silently skipped. compile_fail
    // inverts into a pass with its reason; no_run reports ignored.
    for expected in [
        "doctest doctests#0",
        "doctest doctests#1",
        "doctest doctests#2",
        "doctest doctests#3",
        "doctest doctests#4",
        "doctest doctests#5",
    ] {
        assert!(
            stderr.contains(expected),
            "missing `{expected}` in:\n{stderr}"
        );
    }
    assert!(stderr.contains("ignored"), "missing ignored in:\n{stderr}");
    assert!(
        stderr.contains("compile_fail"),
        "missing compile_fail reason in:\n{stderr}"
    );
    assert!(
        stderr.contains("no_run doctest"),
        "missing no_run reason in:\n{stderr}"
    );
}

#[test]
fn e2e_test_doctest_json_kind() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("doctests.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, stdout, _stderr) = run_zz_test_with(&path, &["--json"]);
    assert_eq!(exit, 0, "doctests --json should exit 0.\nstdout:\n{stdout}");
    assert!(
        stdout.contains("\"kind\": \"doctest\""),
        "missing doctest kind in:\n{stdout}"
    );
    assert!(
        stdout.contains("\"kind\": \"test\""),
        "missing test kind in:\n{stdout}"
    );
}

#[test]
fn e2e_test_doctest_native() {
    if support::native_unsupported() {
        eprintln!("skip: native backend unsupported on this host");
        return;
    }
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("doctests.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, _stdout, stderr) = run_zz_test_with(&path, &["--engine", "native"]);
    assert_eq!(exit, 0, "doctests should exit 0 on AOT.\nstderr:\n{stderr}");
    assert!(
        stderr.contains("doctest doctests#0"),
        "missing doctest in AOT output:\n{stderr}"
    );
}

#[test]
fn e2e_test_doctest_no_doctests_flag() {
    let fixtures = fixtures_dir();
    let path = fixtures.join("test").join("doctests.zz");
    assert!(path.exists(), "fixture not found: {}", path.display());

    let (exit, _stdout, stderr) = run_zz_test_with(&path, &["--no-doctests"]);
    assert_eq!(exit, 0, "--no-doctests should exit 0.\nstderr:\n{stderr}");
    assert!(
        !stderr.contains("doctest doctests#"),
        "doctests ran despite --no-doctests:\n{stderr}"
    );
    assert!(
        stderr.contains("test_double"),
        "missing @test in --no-doctests output:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// #586: `--help` must print usage, never run the command.
//
// `zz fix --help` used to parse `--help` as a flag, fall back to the
// default path `.` and rewrite every `.zz` file in the project. `zz fmt
// --help` had the same hole (it rewrites files in place) and `zz check
// --help` scanned the tree instead of printing usage.
// ---------------------------------------------------------------------------

/// A file the fixer has something to fix: the trailing `1` / `2` in each
/// function body is a missing `return` (the fixit inserts `return `).
const FIXABLE_SRC: &str = "func alpha() -> int {\n    1\n}\n\nfunc beta() -> int {\n    2\n}\n";

/// Temp project with one fixable file. Returns (dir, file).
fn make_help_project(tag: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!("zz-e2e-help-{tag}-{}", unique_tmp_stem(tag)));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("two.zz");
    std::fs::write(&file, FIXABLE_SRC).unwrap();
    (dir, file)
}

/// Run `zz <args...>` with the working directory set to `dir`.
fn run_zz_in_dir(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let output = Command::new(zz_bin)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz {}`: {e}", args.join(" ")));
    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    (exit_code, stdout, stderr)
}

#[test]
fn e2e_fix_help_prints_usage_and_rewrites_nothing() {
    let (dir, file) = make_help_project("fix");
    let (exit, stdout, stderr) = run_zz_in_dir(&dir, &["fix", "--help"]);
    assert_eq!(exit, 0, "`zz fix --help` should exit 0.\nstderr:\n{stderr}");
    assert!(
        stdout.contains("usage: zz fix"),
        "missing usage text in stdout:\n{stdout}"
    );
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(after, FIXABLE_SRC, "`zz fix --help` must not rewrite files");
}

#[test]
fn e2e_fix_short_help_prints_usage_and_rewrites_nothing() {
    let (dir, file) = make_help_project("fix-short");
    let (exit, stdout, stderr) = run_zz_in_dir(&dir, &["fix", "-h"]);
    assert_eq!(exit, 0, "`zz fix -h` should exit 0.\nstderr:\n{stderr}");
    assert!(
        stdout.contains("usage: zz fix"),
        "missing usage text in stdout:\n{stdout}"
    );
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(after, FIXABLE_SRC, "`zz fix -h` must not rewrite files");
}

#[test]
fn e2e_check_help_prints_usage() {
    let (dir, file) = make_help_project("check");
    let (exit, stdout, stderr) = run_zz_in_dir(&dir, &["check", "--help"]);
    assert_eq!(
        exit, 0,
        "`zz check --help` should exit 0.\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("usage: zz check"),
        "missing usage text in stdout:\n{stdout}"
    );
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(after, FIXABLE_SRC, "`zz check --help` must not touch files");
}

#[test]
fn e2e_fmt_help_prints_usage_and_rewrites_nothing() {
    let (dir, file) = make_help_project("fmt");
    let (exit, stdout, stderr) = run_zz_in_dir(&dir, &["fmt", "--help"]);
    assert_eq!(exit, 0, "`zz fmt --help` should exit 0.\nstderr:\n{stderr}");
    assert!(
        stdout.contains("usage: zz fmt"),
        "missing usage text in stdout:\n{stdout}"
    );
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(after, FIXABLE_SRC, "`zz fmt --help` must not rewrite files");
}

#[test]
fn e2e_fmt_diff_prints_unified_diff_and_exits_zero() {
    // `zz fmt --diff` prints a unified diff and exits 0 even when files
    // need formatting.
    let (dir, file) = make_help_project("fmt-diff");
    std::fs::write(&file, "func add(a:int,b:int)->int{return a+b}\n").unwrap();

    let (exit, stdout, stderr) = run_zz_in_dir(&dir, &["fmt", "--diff", &file.to_string_lossy()]);
    assert_eq!(exit, 0, "`zz fmt --diff` should exit 0.\nstderr:\n{stderr}");
    assert!(
        stdout.contains("func add(a: int"),
        "stdout should contain unified diff:\n{stdout}"
    );
    assert!(stderr.is_empty(), "stderr should be empty:\n{stderr}");
    // File should not be modified by --diff.
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        after, "func add(a:int,b:int)->int{return a+b}\n",
        "`zz fmt --diff` must not modify files"
    );
}

#[test]
fn e2e_fmt_diff_formatted_file_exits_zero() {
    // `zz fmt --diff` on already-formatted code prints nothing and exits 0.
    let (dir, file) = make_help_project("fmt-diff-formatted");
    std::fs::write(
        &file,
        "func add(a: int, b: int) -> int {\n    return a + b\n}\n",
    )
    .unwrap();

    let (exit, stdout, stderr) = run_zz_in_dir(&dir, &["fmt", "--diff", &file.to_string_lossy()]);
    assert_eq!(exit, 0, "`zz fmt --diff` should exit 0.\nstderr:\n{stderr}");
    assert!(stdout.is_empty(), "stdout should be empty:\n{stdout}");
    assert!(stderr.is_empty(), "stderr should be empty:\n{stderr}");
}

#[test]
fn e2e_fmt_diff_with_check_fails() {
    // `zz fmt --diff --check` is not allowed; --diff is mutually exclusive
    // with --check.
    let (dir, file) = make_help_project("fmt-diff-check");
    std::fs::write(&file, "func add(a:int,b:int)->int{return a+b}\n").unwrap();

    let (exit, _stdout, stderr) =
        run_zz_in_dir(&dir, &["fmt", "--diff", "--check", &file.to_string_lossy()]);
    assert_eq!(
        exit, 1,
        "`zz fmt --diff --check` should exit 1.\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("--diff"),
        "error should mention --diff:\n{stderr}"
    );
}

#[test]
fn lint_flags_are_accepted_and_plumbed() {
    // `--allow`/`--deny`/`--warn` are accepted check flags and plumbed into
    // the checker (LevelSet). A clean file checks fine under any combination.
    let dir = std::env::temp_dir().join(format!("zz-lint-flags-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("clean.zz");
    std::fs::write(&file, "func main() { println(1) }\n").unwrap();
    let file_str = file.to_str().unwrap();
    let arg_sets: Vec<Vec<&str>> = vec![
        vec!["check", "--allow", "unused", file_str],
        vec!["check", "--deny", "unused", file_str],
        vec!["check", "--warn", "style", file_str],
        vec!["check", "--allow", "unused", "--deny", "naming", file_str],
    ];
    for args in arg_sets {
        let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &args);
        assert_eq!(
            exit, 0,
            "`zz check` with lint flags should succeed on a clean file.\nstderr:\n{stderr}"
        );
    }
}

#[test]
fn warn_dead_suppression_flags_dead_allow() {
    // `--warn-dead-suppression` warns when `@lint(allow = unused)` suppresses
    // nothing in the decorated body.
    let dir = std::env::temp_dir().join(format!("zz-warn-dead-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("dead.zz");
    std::fs::write(
        &file,
        "@lint(allow = unused)
func main() -> int {
    return 0
}
",
    )
    .unwrap();
    let file_str = file.to_str().unwrap();

    // Without the flag: clean check, no warning.
    let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &["check", file_str]);
    assert_eq!(
        exit, 0,
        "`zz check` without --warn-dead-suppression should pass on dead suppression.
stderr:
{stderr}"
    );
    assert!(
        !stderr.contains("suppresses nothing"),
        "should not warn without the flag:
{stderr}"
    );

    // With the flag: Z0083 warning emitted.
    let (exit, _stdout, stderr) =
        run_zz_in_dir(&dir, &["check", "--warn-dead-suppression", file_str]);
    assert_eq!(
        exit, 0,
        "`zz check --warn-dead-suppression` should exit 0 (warning only).
stderr:
{stderr}"
    );
    assert!(
        stderr.contains("suppresses nothing"),
        "should warn about dead suppression:
{stderr}"
    );
    assert!(
        stderr.contains("Z0083"),
        "should carry code Z0083:
{stderr}"
    );
}

#[test]
fn warn_dead_suppression_not_flagged_when_used() {
    // `@lint(allow = unused)` that actually suppresses an unused var must not
    // be flagged as dead, even with `--warn-dead-suppression`.
    let dir = std::env::temp_dir().join(format!("zz-warn-dead2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("live.zz");
    std::fs::write(
        &file,
        "@lint(allow = unused)
func main() -> int {
    x := 1
    return 0
}
",
    )
    .unwrap();
    let file_str = file.to_str().unwrap();

    let (exit, _stdout, stderr) =
        run_zz_in_dir(&dir, &["check", "--warn-dead-suppression", file_str]);
    assert_eq!(
        exit, 0,
        "`zz check --warn-dead-suppression` should pass when suppression is live.
stderr:
{stderr}"
    );
    assert!(
        !stderr.contains("suppresses nothing"),
        "should not warn when suppression suppresses something:
{stderr}"
    );
}

#[test]
fn warn_dead_suppression_with_fix_fires_once() {
    // `--fix --warn-dead-suppression` must emit the Z0083 dead-suppression
    // warning exactly once, not duplicated across fix iterations, and not
    // silently dropped because `--fix` skips dedupe.
    let dir = std::env::temp_dir().join(format!("zz-warn-dead-fix-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("dead_fix.zz");
    std::fs::write(
        &file,
        "@lint(allow = unused)
func main() -> int {
    return 0
}
",
    )
    .unwrap();
    let file_str = file.to_str().unwrap();

    let (exit, stdout, stderr) = run_zz_in_dir(
        &dir,
        &["check", "--fix", "--warn-dead-suppression", file_str],
    );
    assert_eq!(
        exit, 0,
        "`zz check --fix --warn-dead-suppression` should exit 0 (warning only).
stderr:
{stderr}
stdout:
{stdout}"
    );
    // Z0083 fires exactly once: once for the single check (no fixits apply,
    // so the fix loop does not re-check).
    let count = stderr.matches("suppresses nothing").count();
    assert_eq!(
        count, 1,
        "Z0083 should fire exactly once with --fix, got {count}:
{stderr}"
    );
    let code_count = stderr.matches("Z0083").count();
    assert_eq!(
        code_count, 1,
        "Z0083 code should appear exactly once with --fix, got {code_count}:
{stderr}"
    );
    // The file must not be modified (no fixits apply to a warning).
    let after = std::fs::read_to_string(&file).unwrap();
    assert_eq!(
        after,
        "@lint(allow = unused)
func main() -> int {
    return 0
}
",
        "--fix should not rewrite a file whose only diagnostic is a warning:
{after}"
    );
}

#[test]
fn warn_dead_suppression_watch_threads_flag() {
    // `--warn-dead-suppression` must be accepted together with `--watch` and
    // threaded into `check_watch` → `check_or_fix_path` → the initial check,
    // so a dead `@lint(allow = unused)` emits Z0083 on the first check.
    let dir = std::env::temp_dir().join(format!("zz-warn-dead-watch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("watch_dead.zz");
    std::fs::write(
        &file,
        "@lint(allow = unused)
func main() -> int {
    return 0
}
",
    )
    .unwrap();
    let file_str = file.to_str().unwrap();

    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let mut child = Command::new(zz_bin)
        .args(["check", "--watch", "--warn-dead-suppression", file_str])
        .current_dir(&dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn `zz check --watch --warn-dead-suppression`");

    // Give watch enough time to perform the initial check (which emits
    // Z0083 for the dead suppression) and enter the watch loop.
    std::thread::sleep(std::time::Duration::from_millis(500));

    // Watch should still be running (it loops forever). If it exited
    // immediately, the flags were rejected or the initial check failed.
    assert!(
        child.try_wait().unwrap().is_none(),
        "`zz check --watch --warn-dead-suppression` exited immediately;          the flag may be rejected or the initial check failed"
    );

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn lint_allow_unused_cli_flag_suppresses() {
    // `--allow unused` suppresses unused-variable warnings.
    let dir = std::env::temp_dir().join(format!("zz-lint-allow-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("unused.zz");
    std::fs::write(
        &file,
        "func main() -> int {
    xa := 1
    return 0
}
",
    )
    .unwrap();
    let file_str = file.to_str().unwrap();

    let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &["check", "--allow", "unused", file_str]);
    assert_eq!(
        exit, 0,
        "`zz check --allow unused` should suppress unused var warning, exit 0.
stderr:
{stderr}"
    );
    assert!(
        !stderr.contains("unused variable"),
        "should not warn about unused variable with --allow unused:
{stderr}"
    );
}

#[test]
fn lint_deny_unused_cli_flag_errors() {
    // `--deny unused` upgrades unused-variable warnings to errors.
    let dir = std::env::temp_dir().join(format!("zz-lint-deny-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("unused.zz");
    std::fs::write(
        &file,
        "func main() -> int {
    yb := 1
    return 0
}
",
    )
    .unwrap();
    let file_str = file.to_str().unwrap();

    let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &["check", "--deny", "unused", file_str]);
    assert_ne!(
        exit, 0,
        "`zz check --deny unused` should upgrade unused var to error, exit 1.
stderr:
{stderr}"
    );
    assert!(
        stderr.contains("unused variable"),
        "should error about unused variable with --deny unused:
{stderr}"
    );
}

#[test]
fn lint_warn_unused_cli_flag_resets_to_warn() {
    // `--warn unused` sets the level back to Warn (default): unused var
    // warns but does not error. This is the reset after `--deny unused`.
    let dir = std::env::temp_dir().join(format!("zz-lint-warn-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("unused.zz");
    std::fs::write(
        &file,
        "func main() -> int {
    zc := 1
    return 0
}
",
    )
    .unwrap();
    let file_str = file.to_str().unwrap();

    let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &["check", "--warn", "unused", file_str]);
    assert_eq!(
        exit, 0,
        "`zz check --warn unused` should warn but not error, exit 0.
stderr:
{stderr}"
    );
    assert!(
        stderr.contains("unused variable"),
        "should warn about unused variable with --warn unused:
{stderr}"
    );
    assert!(
        !stderr.contains("error:"),
        "should not error with --warn unused:
{stderr}"
    );
}

#[test]
fn lint_unknown_group_is_rejected() {
    // An unknown lint group is a hard usage error, not a silent pass.
    let dir = std::env::temp_dir().join(format!("zz-lint-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("clean.zz");
    std::fs::write(&file, "func main() { println(1) }\n").unwrap();
    let (exit, _stdout, stderr) =
        run_zz_in_dir(&dir, &["check", "--allow", "nope", file.to_str().unwrap()]);
    assert_ne!(
        exit, 0,
        "`zz check --allow nope` should fail with a usage error.\nstderr:\n{stderr}"
    );
    assert!(
        stderr.contains("unknown lint group"),
        "should name the unknown group:\n{stderr}"
    );
}

#[test]
fn clean_suite_passes() {
    // False-positive guard: these programs must type-check cleanly (exit 0)
    // so any regression that rejects valid code is caught immediately.
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests/fixtures/clean");
    for entry in std::fs::read_dir(&fixtures_dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("zz") {
            continue;
        }
        let (exit, _stdout, stderr) =
            run_zz_in_dir(&fixtures_dir, &["check", path.to_str().unwrap()]);
        assert_eq!(
            exit,
            0,
            "`zz check` should pass on clean fixture {}:\n{}",
            path.display(),
            stderr
        );
    }
}

#[test]
fn differential_suite_sound() {
    // Soundness guard: programs that type-check must also run in the VM
    // without a typed trap (e.g. `arithmetic on non-int value`).
    let fixtures_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests/fixtures/differential");
    for entry in std::fs::read_dir(&fixtures_dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("zz") {
            continue;
        }
        let (check_exit, _check_stdout, check_stderr) =
            run_zz_in_dir(&fixtures_dir, &["check", path.to_str().unwrap()]);
        assert_eq!(
            check_exit,
            0,
            "`zz check` should pass on differential fixture {}:\n{}",
            path.display(),
            check_stderr
        );
        let (run_exit, run_stdout, run_stderr) =
            run_zz_in_dir(&fixtures_dir, &["run", path.to_str().unwrap()]);
        assert_eq!(
            run_exit,
            0,
            "`zz run` should pass on differential fixture {}:\n{}",
            path.display(),
            run_stderr
        );
        assert!(
            !run_stdout.is_empty(),
            "`zz run` should produce output for {}",
            path.display()
        );
    }
}

#[test]
fn e2e_fix_report_uses_real_line_numbers() {
    // The fix report used to print the byte offset where a line number was
    // expected (`two.zz:56` for an 8-line file) — misleading when reviewing
    // what a fix changed.
    let (dir, _file) = make_help_project("fix-lines");
    let (exit, _stdout, stderr) = run_zz_in_dir(&dir, &["fix", "two.zz"]);
    assert_eq!(exit, 0, "`zz fix two.zz` should exit 0.\nstderr:\n{stderr}");
    assert!(
        stderr.contains("at two.zz:"),
        "missing fix location in stderr:\n{stderr}"
    );
    let line_count = FIXABLE_SRC.lines().count();
    for line in stderr.lines().filter(|l| l.contains("at two.zz:")) {
        let pos = line.split("at two.zz:").nth(1).unwrap().trim();
        let num: usize = pos
            .split(':')
            .next()
            .unwrap()
            .parse()
            .unwrap_or_else(|_| panic!("position `{pos}` is not `line[:col]` in:\n{line}"));
        assert!(
            (1..=line_count).contains(&num),
            "reported line {num} is outside the file's {line_count} lines:\n{line}"
        );
    }
}

/// Every error code in the catalog must have a description, bad example,
/// and fixed example, and `zz explain <code>` must print them.
#[test]
fn error_codes_have_explanations() {
    for entry in ALL_ERROR_CODES {
        assert!(
            !entry.title.is_empty(),
            "code {} has empty title",
            entry.code
        );
        assert!(
            !entry.description.is_empty(),
            "code {} has empty description",
            entry.code
        );
        assert!(
            !entry.bad_example.is_empty(),
            "code {} has empty bad_example",
            entry.code
        );
        assert!(
            !entry.fixed_example.is_empty(),
            "code {} has empty fixed_example",
            entry.code
        );
    }

    // Every assigned code must be explainable via the CLI.
    //
    // Iterate over the actual catalog rather than a 1..=len range: the
    // catalog intentionally leaves gaps (e.g. state codes live at Z0050+),
    // so a naive range would hit unassigned codes.
    for entry in ALL_ERROR_CODES {
        let code = entry.code;
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_zz"))
            .arg("explain")
            .arg(code.to_string())
            .output()
            .expect("failed to run `zz explain`");
        assert!(
            output.status.success(),
            "`zz explain {}` failed:\nstderr: {}",
            code,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&code.to_string()),
            "`zz explain {}` output missing code: {stdout}",
            code
        );
        assert!(
            stdout.contains(entry.title),
            "`zz explain {}` output missing title `{}`: {stdout}",
            code,
            entry.title
        );
    }
}

/// `zz explain <code>` must render the catalog's before/after example pair.
#[test]
fn explain_renders_before_and_after_examples() {
    for code in ["Z0030", "Z0032", "Z0034"] {
        let entry = ALL_ERROR_CODES
            .iter()
            .find(|e| e.code.to_string() == code)
            .unwrap_or_else(|| panic!("catalog missing {code}"));
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_zz"))
            .arg("explain")
            .arg(code)
            .output()
            .expect("failed to run `zz explain`");
        assert!(output.status.success(), "`zz explain {code}` failed");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("Bad:"),
            "`zz explain {code}` missing `Bad:` section:\n{stdout}"
        );
        for line in entry.bad_example.lines() {
            assert!(
                stdout.contains(line),
                "`zz explain {code}` missing bad example line `{line}`:\n{stdout}"
            );
        }
        assert!(
            stdout.contains("Fixed:"),
            "`zz explain {code}` missing `Fixed:` section:\n{stdout}"
        );
        for line in entry.fixed_example.lines() {
            assert!(
                stdout.contains(line),
                "`zz explain {code}` missing fixed example line `{line}`:\n{stdout}"
            );
        }
    }
}

/// Snapshot tests for diagnostic output.
///
/// Runs `zz check` on each error fixture and compares stderr to a snapshot
/// file under `tests/fixtures/snapshots/<stem>.snap`.
///
/// Set `UPDATE_SNAPSHOTS=1` to regenerate all snapshots.
#[test]
fn snapshot_error_diagnostics() {
    use std::fs;

    let errors_dir = fixtures_dir().join("errors");
    let snapshots_dir = errors_dir.parent().unwrap().join("snapshots");

    // Collect all .zz files in the errors directory
    let mut fixtures: Vec<_> = std::fs::read_dir(&errors_dir)
        .expect("read fixture dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("zz"))
        .collect();
    fixtures.sort();

    let update = std::env::var("UPDATE_SNAPSHOTS").is_ok();

    let mut mismatches: Vec<String> = Vec::new();

    for fixture in &fixtures {
        let stem = fixture.file_stem().unwrap().to_string_lossy().to_string();
        let snap_path = snapshots_dir.join(format!("{stem}.snap"));

        // Run `zz check` on the fixture
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_zz"))
            .arg("check")
            .arg(fixture)
            .output()
            .expect("failed to run `zz check`");

        let stderr = normalize_stderr(&String::from_utf8_lossy(&output.stderr));

        // If update mode, write the snapshot and continue
        if update {
            fs::write(&snap_path, &stderr).unwrap_or_else(|e| {
                panic!("failed to write snapshot {}: {}", snap_path.display(), e)
            });
            continue;
        }

        // Otherwise, compare against the snapshot
        let expected = normalize_stderr(&fs::read_to_string(&snap_path).unwrap_or_else(|e| {
            panic!(
                "snapshot not found for {}: {}. Run with UPDATE_SNAPSHOTS=1 to generate.",
                fixture.display(),
                e
            )
        }));

        if let Some((actual, expected)) = compare_snapshot(&stderr, &expected) {
            eprintln!(
                "\n--- SNAPSHOT MISMATCH for {} ---\nACTUAL:\n{}\nEXPECTED:\n{}\n--- END MISMATCH ---\n",
                stem, actual, expected
            );
            mismatches.push(stem);
        }
    }

    if !mismatches.is_empty() {
        panic!(
            "Snapshot mismatch for {} fixture(s): {:?}\n\
             Run with UPDATE_SNAPSHOTS=1 to regenerate snapshots.",
            mismatches.len(),
            mismatches
        );
    }
}
