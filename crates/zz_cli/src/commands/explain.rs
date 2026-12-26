//! Phase D: `explain` command extracted from `main.rs`.
//!
//! Contains `explain_cmd`, `explain_command`, and `explain_list_command`.

use std::process::ExitCode;

use zz_frontend::diag::{error_code_lookup, ErrorCode, ALL_ERROR_CODES};

/// `zz explain [<code>]` dispatch entry.
pub(crate) fn explain_cmd(rest: &[String]) -> ExitCode {
    if rest.is_empty() {
        return explain_list_command();
    }
    explain_command(rest)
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
            if let Some(source) = entry.example_source {
                println!();
                println!("Your code pattern:");
                for line in source.lines() {
                    println!("  {line}");
                }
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
