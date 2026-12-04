//! Prose metadata for every stdlib entry: what it does, which module it
//! belongs to, and whether it has a successor.
//!
//! Orthogonal to [`FuncSig`] (`zz_checker_core`) so the codegen/FFI tables
//! that depend on `FuncSig` are untouched. Suggestions consume this via
//! [`meta_for`] to append "— does X" and "in module Y" to diagnostics.

use std::collections::HashMap;
use std::sync::OnceLock;

use zz_checker::canonical_std_name;

/// Prose + deprecation info for a single stdlib entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdMeta {
    /// One-line human description, e.g. "removes whitespace from both ends".
    pub description: Option<&'static str>,
    /// Module head for grouping, e.g. `"fs"`, `"math"`. `None` for bare
    /// builtins (`print`, `println`, `len`) that need no import.
    pub module: Option<&'static str>,
    /// If this API is deprecated, the successor name to suggest instead.
    pub replaced_by: Option<&'static str>,
}

/// Process-wide cached table: qualified name -> `StdMeta`.
pub fn stdlib_meta() -> &'static HashMap<String, StdMeta> {
    static CACHED: OnceLock<HashMap<String, StdMeta>> = OnceLock::new();
    CACHED.get_or_init(build_meta)
}

/// Look up metadata for a name, resolving both `std.*` and short spellings
/// (e.g. `fs.delete` and `std.fs.delete` both hit the same row).
pub fn meta_for(name: &str) -> Option<StdMeta> {
    stdlib_meta()
        .get(name)
        .cloned()
        .or_else(|| canonical_std_name(name).and_then(|c| stdlib_meta().get(&c).cloned()))
}

fn build_meta() -> HashMap<String, StdMeta> {
    let mut m: HashMap<String, StdMeta> = HashMap::new();

    // ---- bare builtins (no import required) ----
    m.insert(
        "print".to_string(),
        meta(None, Some("prints a value to stdout"), None),
    );
    m.insert(
        "println".to_string(),
        meta(None, Some("prints a line to stdout"), None),
    );
    m.insert(
        "input".to_string(),
        meta(None, Some("reads a line from stdin"), None),
    );
    m.insert(
        "len".to_string(),
        meta(None, Some("returns the length of a value"), None),
    );
    m.insert(
        "range".to_string(),
        meta(None, Some("produces a range of integers"), None),
    );

    // ---- std.str ----
    m.insert(
        "std.str.length".to_string(),
        meta(
            Some("str"),
            Some("returns the byte length of a string"),
            None,
        ),
    );
    m.insert(
        "std.str.contains".to_string(),
        meta(
            Some("str"),
            Some("reports whether a string contains a substring"),
            None,
        ),
    );
    m.insert(
        "std.str.find".to_string(),
        meta(
            Some("str"),
            Some("finds the first index of a substring"),
            None,
        ),
    );
    m.insert(
        "std.str.rfind".to_string(),
        meta(
            Some("str"),
            Some("finds the last index of a substring"),
            None,
        ),
    );
    m.insert(
        "std.str.trim".to_string(),
        meta(
            Some("str"),
            Some("removes whitespace from both ends of a string"),
            None,
        ),
    );
    m.insert(
        "std.str.trim_start".to_string(),
        meta(
            Some("str"),
            Some("removes leading whitespace from a string"),
            None,
        ),
    );
    m.insert(
        "std.str.trim_end".to_string(),
        meta(
            Some("str"),
            Some("removes trailing whitespace from a string"),
            None,
        ),
    );
    m.insert(
        "std.str.to_upper".to_string(),
        meta(
            Some("str"),
            Some("returns an uppercase copy of a string"),
            None,
        ),
    );
    m.insert(
        "std.str.to_lower".to_string(),
        meta(
            Some("str"),
            Some("returns a lowercase copy of a string"),
            None,
        ),
    );
    m.insert(
        "std.str.replace".to_string(),
        meta(
            Some("str"),
            Some("replaces occurrences of a substring"),
            None,
        ),
    );
    m.insert(
        "std.str.split".to_string(),
        meta(
            Some("str"),
            Some("splits a string on a separator into parts"),
            None,
        ),
    );
    m.insert(
        "std.str.starts_with".to_string(),
        meta(
            Some("str"),
            Some("reports whether a string starts with a prefix"),
            None,
        ),
    );
    m.insert(
        "std.str.ends_with".to_string(),
        meta(
            Some("str"),
            Some("reports whether a string ends with a suffix"),
            None,
        ),
    );
    m.insert(
        "std.str.repeat".to_string(),
        meta(Some("str"), Some("repeats a string n times"), None),
    );
    m.insert(
        "std.str.count".to_string(),
        meta(
            Some("str"),
            Some("counts non-overlapping occurrences of a substring"),
            None,
        ),
    );
    m.insert(
        "std.str.is_empty".to_string(),
        meta(Some("str"), Some("reports whether a string is empty"), None),
    );
    m.insert(
        "std.str.reverse".to_string(),
        meta(
            Some("str"),
            Some("returns a reversed copy of a string"),
            None,
        ),
    );
    m.insert(
        "std.str.pad_left".to_string(),
        meta(
            Some("str"),
            Some("pads a string on the left to a width"),
            None,
        ),
    );
    m.insert(
        "std.str.byte_len".to_string(),
        meta(
            Some("str"),
            Some("returns the byte length of a string"),
            None,
        ),
    );
    m.insert(
        "std.str.ord".to_string(),
        meta(
            Some("str"),
            Some("returns the code point of a character at an index"),
            None,
        ),
    );
    m.insert(
        "std.str.chr".to_string(),
        meta(
            Some("str"),
            Some("returns the character for a code point"),
            None,
        ),
    );
    m.insert(
        "std.str.classify".to_string(),
        meta(Some("str"), Some("classifies each byte of a string"), None),
    );

    // ---- std.vec ----
    m.insert(
        "std.vec.push".to_string(),
        meta(Some("vec"), Some("appends an element to a vector"), None),
    );
    m.insert(
        "std.vec.pop".to_string(),
        meta(
            Some("vec"),
            Some("removes and returns the last element"),
            None,
        ),
    );
    m.insert(
        "std.vec.len".to_string(),
        meta(Some("vec"), Some("returns the number of elements"), None),
    );
    m.insert(
        "std.vec.map".to_string(),
        meta(
            Some("vec"),
            Some("maps a function over a vector's elements"),
            None,
        ),
    );
    m.insert(
        "std.vec.filter".to_string(),
        meta(
            Some("vec"),
            Some("keeps elements that satisfy a predicate"),
            None,
        ),
    );
    m.insert(
        "std.vec.zip".to_string(),
        meta(Some("vec"), Some("pairs elements of two vectors"), None),
    );

    // ---- std.fs ----
    m.insert(
        "std.fs.read".to_string(),
        meta(Some("fs"), Some("reads a file's contents as bytes"), None),
    );
    m.insert(
        "std.fs.write".to_string(),
        meta(Some("fs"), Some("writes bytes to a file"), None),
    );
    m.insert(
        "std.fs.delete".to_string(),
        meta(Some("fs"), Some("deletes the file at the given path"), None),
    );
    m.insert(
        "std.fs.exists".to_string(),
        meta(Some("fs"), Some("reports whether a path exists"), None),
    );
    m.insert(
        "std.fs.remove".to_string(),
        meta(Some("fs"), Some("removes a file or empty directory"), None),
    );
    m.insert(
        "std.fs.rename".to_string(),
        meta(
            Some("fs"),
            Some("renames or moves a file or directory"),
            None,
        ),
    );
    m.insert(
        "std.fs.read_dir".to_string(),
        meta(Some("fs"), Some("lists the entries in a directory"), None),
    );
    m.insert(
        "std.fs.cwd".to_string(),
        meta(
            Some("fs"),
            Some("returns the current working directory"),
            None,
        ),
    );

    // ---- std.math ----
    m.insert(
        "std.math.sin".to_string(),
        meta(Some("math"), Some("sine of an angle in radians"), None),
    );
    m.insert(
        "std.math.cos".to_string(),
        meta(Some("math"), Some("cosine of an angle in radians"), None),
    );
    m.insert(
        "std.math.tan".to_string(),
        meta(Some("math"), Some("tangent of an angle in radians"), None),
    );
    m.insert(
        "std.math.sqrt".to_string(),
        meta(Some("math"), Some("square root of a number"), None),
    );
    m.insert(
        "std.math.pow".to_string(),
        meta(Some("math"), Some("raises a number to a power"), None),
    );
    m.insert(
        "std.math.floor".to_string(),
        meta(Some("math"), Some("rounds a number down"), None),
    );
    m.insert(
        "std.math.ceil".to_string(),
        meta(Some("math"), Some("rounds a number up"), None),
    );
    m.insert(
        "std.math.round".to_string(),
        meta(
            Some("math"),
            Some("rounds a number to the nearest integer"),
            None,
        ),
    );
    m.insert(
        "std.math.abs".to_string(),
        meta(Some("math"), Some("absolute value of a number"), None),
    );
    m.insert(
        "std.math.min".to_string(),
        meta(Some("math"), Some("smaller of two numbers"), None),
    );
    m.insert(
        "std.math.max".to_string(),
        meta(Some("math"), Some("larger of two numbers"), None),
    );
    m.insert(
        "std.math.random".to_string(),
        meta(Some("math"), Some("a random float in [0, 1)"), None),
    );
    m.insert(
        "std.math.PI".to_string(),
        meta(Some("math"), Some("the constant π"), None),
    );
    m.insert(
        "std.math.E".to_string(),
        meta(Some("math"), Some("the constant e"), None),
    );

    // ---- std.json ----
    m.insert(
        "std.json.parse".to_string(),
        meta(
            Some("json"),
            Some("parses a JSON string into a value"),
            None,
        ),
    );
    m.insert(
        "std.json.stringify".to_string(),
        meta(
            Some("json"),
            Some("serializes a value to a JSON string"),
            None,
        ),
    );
    m.insert(
        "std.json.get".to_string(),
        meta(Some("json"), Some("gets a field from a JSON object"), None),
    );
    m.insert(
        "std.json.as_str".to_string(),
        meta(Some("json"), Some("reads a JSON value as a string"), None),
    );
    m.insert(
        "std.json.as_int".to_string(),
        meta(Some("json"), Some("reads a JSON value as an integer"), None),
    );
    m.insert(
        "std.json.as_float".to_string(),
        meta(Some("json"), Some("reads a JSON value as a float"), None),
    );
    m.insert(
        "std.json.as_bool".to_string(),
        meta(Some("json"), Some("reads a JSON value as a boolean"), None),
    );

    // ---- std.http ----
    m.insert(
        "std.http.get".to_string(),
        meta(Some("http"), Some("performs an HTTP GET request"), None),
    );
    m.insert(
        "std.http.post".to_string(),
        meta(Some("http"), Some("performs an HTTP POST request"), None),
    );
    m.insert(
        "std.http.server".to_string(),
        meta(Some("http"), Some("creates an HTTP server"), None),
    );

    // ---- std.env ----
    m.insert(
        "std.env.cwd".to_string(),
        meta(
            Some("env"),
            Some("returns the current working directory"),
            None,
        ),
    );
    m.insert(
        "std.env.home_dir".to_string(),
        meta(Some("env"), Some("returns the user's home directory"), None),
    );
    m.insert(
        "std.env.tmp_dir".to_string(),
        meta(Some("env"), Some("returns the temporary directory"), None),
    );
    m.insert(
        "std.env.os".to_string(),
        meta(Some("env"), Some("returns the operating system name"), None),
    );
    m.insert(
        "std.env.arch".to_string(),
        meta(Some("env"), Some("returns the CPU architecture"), None),
    );

    // ---- std.time ----
    m.insert(
        "std.time.now_ms".to_string(),
        meta(
            Some("time"),
            Some("returns the current time in milliseconds"),
            None,
        ),
    );
    m.insert(
        "std.time.sleep_ms".to_string(),
        meta(
            Some("time"),
            Some("sleeps for a number of milliseconds"),
            None,
        ),
    );

    // ---- std.sys ----
    m.insert(
        "std.sys.os".to_string(),
        meta(Some("sys"), Some("returns the operating system name"), None),
    );
    m.insert(
        "std.sys.arch".to_string(),
        meta(Some("sys"), Some("returns the CPU architecture"), None),
    );
    m.insert(
        "std.sys.cpu_count".to_string(),
        meta(Some("sys"), Some("returns the number of CPUs"), None),
    );
    m.insert(
        "std.sys.hostname".to_string(),
        meta(Some("sys"), Some("returns the host name"), None),
    );

    // ---- std.crypto ----
    m.insert(
        "std.crypto.ed25519_keypair".to_string(),
        meta(Some("crypto"), Some("generates an Ed25519 key pair"), None),
    );
    m.insert(
        "std.crypto.ed25519_sign".to_string(),
        meta(Some("crypto"), Some("signs data with an Ed25519 key"), None),
    );
    m.insert(
        "std.crypto.ed25519_verify".to_string(),
        meta(Some("crypto"), Some("verifies an Ed25519 signature"), None),
    );
    m.insert(
        "std.crypto.rsa_keypair".to_string(),
        meta(Some("crypto"), Some("generates an RSA key pair"), None),
    );

    // ---- std.uuid ----
    m.insert(
        "std.uuid.v4".to_string(),
        meta(Some("uuid"), Some("generates a random v4 UUID"), None),
    );
    m.insert(
        "std.uuid.v7".to_string(),
        meta(Some("uuid"), Some("generates a time-ordered v7 UUID"), None),
    );

    // ---- std.log ----
    m.insert(
        "std.log.get_level".to_string(),
        meta(Some("log"), Some("returns the current log level"), None),
    );
    m.insert(
        "std.log.to_stderr".to_string(),
        meta(Some("log"), Some("sets log output to stderr"), None),
    );

    // ---- std.term ----
    m.insert(
        "std.term.enable_raw".to_string(),
        meta(Some("term"), Some("enables raw terminal input mode"), None),
    );
    m.insert(
        "std.term.disable_raw".to_string(),
        meta(Some("term"), Some("disables raw terminal input mode"), None),
    );
    m.insert(
        "std.term.read_key".to_string(),
        meta(Some("term"), Some("reads a single keypress"), None),
    );

    // ---- std.signal ----
    m.insert(
        "std.signal.run_pending".to_string(),
        meta(Some("signal"), Some("runs pending signal handlers"), None),
    );

    // ---- std.args ----
    m.insert(
        "std.args.parser".to_string(),
        meta(
            Some("args"),
            Some("builds a command-line argument parser"),
            None,
        ),
    );

    // ---- std.process ----
    m.insert(
        "std.process.pid".to_string(),
        meta(
            Some("process"),
            Some("returns the current process id"),
            None,
        ),
    );

    m
}

fn meta(
    module: Option<&'static str>,
    description: Option<&'static str>,
    replaced_by: Option<&'static str>,
) -> StdMeta {
    StdMeta {
        description,
        module,
        replaced_by,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meta_for_returns_descriptions() {
        let m = meta_for("std.str.trim").expect("std.str.trim should have metadata");
        assert_eq!(
            m.description,
            Some("removes whitespace from both ends of a string")
        );
        assert_eq!(m.module, Some("str"));
    }

    #[test]
    fn meta_for_resolves_short_spelling() {
        let by_canonical = meta_for("std.fs.delete").expect("canonical");
        let by_short = meta_for("fs.delete").expect("short spelling");
        assert_eq!(by_canonical, by_short);
    }

    #[test]
    fn meta_for_builtin_has_module_none() {
        let m = meta_for("println").expect("println should have metadata");
        assert_eq!(m.module, None);
        assert_eq!(m.description, Some("prints a line to stdout"));
    }

    #[test]
    fn meta_for_unknown_returns_none() {
        assert!(meta_for("std.nothing.such").is_none());
        assert!(meta_for("nope").is_none());
    }
}
