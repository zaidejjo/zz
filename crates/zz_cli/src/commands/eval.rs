//! Phase D: `eval` command extracted from `main.rs`.
//!
//! Contains `eval_cmd`.

use std::process::ExitCode;

use zz_session::Session;

/// `zz eval <source>` dispatch entry.
pub(crate) fn eval_cmd(rest: &[String]) -> ExitCode {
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
