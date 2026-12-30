//! Fixture feature tags (M0).
//!
//! Every `.zz` fixture under `tests/fixtures/` declares its language
//! features in a leading `// features: ...` header (see
//! `tests/fixtures/FEATURES.md`). This module parses those headers,
//! owns the closed tag vocabulary, and defines the milestone feature
//! subsets (starting with [`M2_FEATURES`]) so later milestones gate on
//! computed fixture sets instead of prose descriptions.

use std::path::Path;

/// Closed tag vocabulary. Kept sorted; the unit test enforces it so
/// additions stay merge-clean. Every tag is kebab-case.
pub const VOCABULARY: &[&str] = &[
    "aliases",
    "array-literal",
    "arrays",
    "assert",
    "atomic",
    "bitwise",
    "bool",
    "bool-logic",
    "break-continue",
    "bytes",
    "capture-by-reference",
    "casts",
    "cli-args",
    "closures",
    "comparison",
    "const",
    "date-time",
    "decorators",
    "default-args",
    "defer",
    "destructuring",
    "dicts",
    "elvis",
    "embed",
    "enums",
    "env-capture",
    "error-case",
    "field-store",
    "float-arith",
    "for-loop",
    "fstrings",
    "func-call",
    "func-return",
    "generics",
    "hof",
    "if-else",
    "if-let",
    "import-alias",
    "imports",
    "indexing",
    "int-arith",
    "known-divergence",
    "locals",
    "loops",
    "match",
    "methods",
    "mutation",
    "nested-closures",
    "nested-index",
    "nondeterministic",
    "option-result",
    "pipe",
    "print",
    "pub-visibility",
    "ranges",
    "recursion",
    "return",
    "selective-import",
    "short-circuit",
    "slicing",
    "state",
    "std-args",
    "std-bytes",
    "std-cell",
    "std-chan",
    "std-colors",
    "std-crypto",
    "std-csv",
    "std-dec",
    "std-encoding",
    "std-env",
    "std-fs",
    "std-http",
    "std-json",
    "std-log",
    "std-map",
    "std-math",
    "std-net",
    "std-path",
    "std-process",
    "std-property",
    "std-regexp",
    "std-set",
    "std-sqlz",
    "std-str",
    "std-sys",
    "std-task",
    "std-term",
    "std-testing-property",
    "std-time",
    "std-unix",
    "std-uuid",
    "std-vec",
    "stdin",
    "string-blocks",
    "string-literal",
    "string-ops",
    "struct-literal",
    "struct-methods",
    "structs",
    "trait",
    "try-question",
    "tuple",
    "tuples",
    "type-inference",
    "vec-insert",
    "vec-push",
    "vfs",
    "vm-only",
    "while-loop",
    "wildcard-import",
    "zz-bench",
    "zz-test",
];

/// M2 lowering subset: ints, floats, bools, locals, if/while, calls,
/// print (comparisons ride along; `for-loop` lowers in M6 with ranges).
/// String *literals* are included: `print("marker")` needs only a const
/// pool entry, not string semantics (`string-ops`, `fstrings`,
/// `string-blocks` stay out). A fixture is an M2 candidate when every
/// tag is in this set.
pub const M2_FEATURES: &[&str] = &[
    "bool-logic",
    "comparison",
    "const",
    "float-arith",
    "func-call",
    "if-else",
    "int-arith",
    "locals",
    "print",
    "string-literal",
    "while-loop",
];

/// True when `tag` is in the closed vocabulary.
pub fn is_valid_tag(tag: &str) -> bool {
    VOCABULARY.contains(&tag)
}

/// Parse the `// features:` header(s) out of ZZ source.
///
/// Only the leading comment block is scanned (stops at the first
/// non-comment, non-blank line). Multiple `// features:` lines union.
/// Returns the sorted, de-duplicated tag list (may be empty).
pub fn parse_features(src: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for line in src.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Some(rest) = t.strip_prefix("//") else {
            break;
        };
        let rest = rest.trim();
        let Some(list) = rest.strip_prefix("features:") else {
            continue;
        };
        for tag in list.split(',') {
            let tag = tag.trim().to_string();
            if !tag.is_empty() && !tags.contains(&tag) {
                tags.push(tag);
            }
        }
    }
    tags.sort();
    tags
}

/// Platform names accepted in a fixture's `// platform:` header tag.
pub const PLATFORM_TAGS: &[&str] = &["unix", "windows"];

/// True when `platform` is a known fixture platform tag.
pub fn is_valid_platform(platform: &str) -> bool {
    PLATFORM_TAGS.contains(&platform)
}

/// Parse the `// platform:` header tag out of ZZ source.
///
/// Only the leading comment block is scanned (same rule as
/// [`parse_features`]). Returns the first declared platform, trimmed, or
/// `None` when the fixture is platform-portable.
pub fn parse_platform(src: &str) -> Option<String> {
    for line in header_comment_lines(src) {
        if let Some(value) = line.strip_prefix("platform:") {
            return Some(value.trim().to_string());
        }
    }
    None
}

/// Leading `//` comment block, with the comment marker stripped and each
/// line trimmed, stopping at the first non-comment non-blank line.
fn header_comment_lines(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for line in src.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let Some(rest) = t.strip_prefix("//") else {
            break;
        };
        out.push(rest.trim());
    }
    out
}

/// Read `path` and parse its feature header. `Err` on IO failure or
/// when the file declares no tags.
pub fn fixture_features(path: &Path) -> Result<Vec<String>, String> {
    let src = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let tags = parse_features(&src);
    if tags.is_empty() {
        return Err(format!(
            "{} declares no `// features:` tags",
            path.display()
        ));
    }
    Ok(tags)
}

/// True when every feature in `features` is a member of `subset`.
pub fn covers_subset(features: &[String], subset: &[&str]) -> bool {
    features.iter().all(|f| subset.contains(&f.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabulary_is_sorted_unique_and_kebab() {
        let mut sorted = VOCABULARY.to_vec();
        sorted.sort_unstable();
        assert_eq!(sorted, VOCABULARY, "VOCABULARY must stay sorted");
        let mut seen = std::collections::HashSet::new();
        for tag in VOCABULARY {
            assert!(seen.insert(tag), "duplicate tag: {tag}");
            assert!(
                tag.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "tag must be kebab-case: {tag}"
            );
        }
    }

    #[test]
    fn milestone_subsets_use_valid_tags() {
        for tag in M2_FEATURES {
            assert!(is_valid_tag(tag), "M2 tag not in vocabulary: {tag}");
        }
    }

    #[test]
    fn parse_single_and_multi_line_headers() {
        assert_eq!(parse_features("// features: print\n"), vec!["print"]);
        assert_eq!(
            parse_features("// E2E: demo\n// features: int-arith, print\nprintln(1)\n"),
            vec!["int-arith", "print"]
        );
        // Union across lines, sorted + de-duplicated.
        assert_eq!(
            parse_features("// features: print, locals\n// features: locals, int-arith\nx := 1\n"),
            vec!["int-arith", "locals", "print"]
        );
        // Stops at code: a later `// features:` is not a header.
        assert_eq!(
            parse_features("x := 1\n// features: print\n"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn subset_gating() {
        let m2 = vec!["int-arith".to_string(), "print".to_string()];
        assert!(covers_subset(&m2, M2_FEATURES));
        let wider = vec!["int-arith".to_string(), "structs".to_string()];
        assert!(!covers_subset(&wider, M2_FEATURES));
    }

    /// Every `// platform:` tag must name a known platform and carry a
    /// reason in the fixture's leading comment block. Walk the real tree so
    /// a bare or typoed tag fails fast.
    #[test]
    fn platform_tags_are_known_and_explained() {
        for path in fixture_files() {
            let src = std::fs::read_to_string(&path).expect("read fixture");
            let Some(platform) = parse_platform(&src) else {
                continue;
            };
            assert!(
                is_valid_platform(&platform),
                "{}: unknown platform tag `{platform}`",
                path.display()
            );
            let explained = header_comment_lines(&src).iter().any(|line| {
                !line.is_empty()
                    && !line.starts_with("features:")
                    && !line.starts_with("platform:")
                    && !line.starts_with("E2E:")
            });
            assert!(
                explained,
                "{}: `// platform: {platform}` needs a comment explaining why",
                path.display()
            );
        }
    }

    #[test]
    fn platform_parser_stops_at_code() {
        assert_eq!(
            parse_platform("// platform: unix\nprintln(1)\n"),
            Some("unix".into())
        );
        assert_eq!(parse_platform("println(1)\n// platform: unix\n"), None);
        assert_eq!(parse_platform("// features: print\n"), None);
    }

    fn fixture_files() -> Vec<std::path::PathBuf> {
        let root =
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let mut files: Vec<std::path::PathBuf> = Vec::new();
        let mut dirs = vec![root];
        while let Some(dir) = dirs.pop() {
            let entries =
                std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("cannot read dir {dir:?}: {e}"));
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().and_then(|s| s.to_str()) == Some("zz") {
                    files.push(path);
                }
            }
        }
        files.sort();
        files
    }

    /// Every `.zz` fixture in the workspace must declare at least one
    /// valid vocabulary tag. Walks the real `tests/fixtures/` tree so a
    /// new untagged (or mistyped-tag) fixture fails fast.
    #[test]
    fn all_fixtures_declare_valid_tags() {
        let files = fixture_files();
        assert!(
            files.len() >= 260,
            "expected the full fixture tree, found {} files",
            files.len()
        );
        let mut problems = Vec::new();
        for path in &files {
            match fixture_features(path) {
                Ok(tags) => {
                    for tag in &tags {
                        if !is_valid_tag(tag) {
                            problems.push(format!("{}: unknown tag `{tag}`", path.display()));
                        }
                    }
                }
                Err(e) => problems.push(e),
            }
        }
        assert!(
            problems.is_empty(),
            "{} fixture tag problem(s):\n{}",
            problems.len(),
            problems.join("\n")
        );
    }
}
