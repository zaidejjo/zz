use serde_json::Value;
use std::path::Path;
use std::process::Command;

/// `zz check --format json` emits a `code` and a `kind` for every diagnostic.
/// Editors and CI rely on these being stable and never null.
#[test]
fn json_diag_has_non_null_code_and_kind() {
    let zz_bin = env!("CARGO_BIN_EXE_zz");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("tests/fixtures/errors/return_missing_else.zz");
    let output = Command::new(zz_bin)
        .arg("check")
        .arg("--format")
        .arg("json")
        .arg(&fixture)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .output()
        .unwrap_or_else(|e| panic!("failed to exec `zz check --format json`: {e}"));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let report: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("JSON output is not valid JSON: {e}\nstdout: {stdout}"));

    let files = report
        .get("files")
        .and_then(|v| v.as_array())
        .expect("JSON report has a `files` array");

    let mut seen = 0;
    for file in files {
        for diag in file
            .get("diagnostics")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            seen += 1;
            assert!(
                diag.get("code").and_then(|v| v.as_str()).is_some(),
                "diagnostic has a non-null `code` string: {diag}"
            );
            assert!(
                diag.get("kind").and_then(|v| v.as_str()).is_some(),
                "diagnostic has a non-null `kind` string: {diag}"
            );
        }
    }
    assert!(seen > 0, "JSON report emitted at least one diagnostic");
}
