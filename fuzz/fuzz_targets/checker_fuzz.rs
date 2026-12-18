#![no_main]

use libfuzzer_sys::fuzz_target;
use std::collections::HashMap;
use zz_checker::check_program;
use zz_frontend::parse;

fuzz_target!(|data: &[u8]| {
    let src = match std::str::from_utf8(data) {
        Ok(s) => s,
        Err(_) => return,
    };
    let parsed = parse(src);
    if !parsed.errors.is_empty() {
        return;
    }
    let result1 = check_program(
        &parsed.program,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    // Determinism: checking the same program twice must yield the same
    // outcome. `check_program` is in-process (no module cache), so a second
    // pass on identical input must not produce a different error count or
    // panic.
    let result2 = check_program(
        &parsed.program,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    assert_eq!(
        result1.errors.len(),
        result2.errors.len(),
        "check_program must be deterministic on repeat input"
    );
});
