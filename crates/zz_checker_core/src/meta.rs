//! Prose metadata for every stdlib entry: what it does, which module it
//! belongs to, whether it has a successor, and its constant value (if any).
//!
//! This is the single source of truth for stdlib metadata (descriptions,
//! module grouping, deprecation successors, and const values).
//! Orthogonal to [`FuncSig`] (`zz_checker_core`) so the codegen/FFI tables
//! that depend on `FuncSig` are untouched. Lives in `zz_checker_core`
//! (not `zz_stdlib`) so that `zz_scope` can consume it without a dependency
//! cycle (`zz_stdlib_meta` → `zz_checker` → `zz_scope`).

use std::collections::HashMap;
use std::sync::OnceLock;

use crate::canonical_std_name;

/// Prose + deprecation info for a single stdlib entry.
#[derive(Debug, Clone, PartialEq)]
pub struct StdMeta {
    /// One-line human description, e.g. "removes whitespace from both ends".
    pub description: Option<&'static str>,
    /// Module head for grouping, e.g. `"fs"`, `"math"`. `None` for bare
    /// builtins (`print`, `println`, `len`) that need no import.
    pub module: Option<&'static str>,
    /// If this API is deprecated, the successor name to suggest instead.
    pub replaced_by: Option<&'static str>,
    /// Constant value when this entry is a static const (e.g. `std.math.PI`).
    /// `None` for functions; `Some(f64)` for const entries.
    pub const_value: Option<f64>,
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
        meta(None, Some("prints a value to stdout"), None, None),
    );
    m.insert(
        "println".to_string(),
        meta(None, Some("prints a line to stdout"), None, None),
    );
    m.insert(
        "input".to_string(),
        meta(None, Some("reads a line from stdin"), None, None),
    );
    m.insert(
        "len".to_string(),
        meta(None, Some("returns the length of a value"), None, None),
    );
    m.insert(
        "range".to_string(),
        meta(None, Some("produces a range of integers"), None, None),
    );

    // ---- std.str ----
    m.insert(
        "std.str.length".to_string(),
        meta(
            Some("str"),
            Some("returns the byte length of a string"),
            Some("len"),
            None,
        ),
    );
    m.insert(
        "std.str.contains".to_string(),
        meta(
            Some("str"),
            Some("reports whether a string contains a substring"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.find".to_string(),
        meta(
            Some("str"),
            Some("finds the first index of a substring"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.rfind".to_string(),
        meta(
            Some("str"),
            Some("finds the last index of a substring"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.trim".to_string(),
        meta(
            Some("str"),
            Some("removes whitespace from both ends of a string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.trim_start".to_string(),
        meta(
            Some("str"),
            Some("removes leading whitespace from a string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.trim_end".to_string(),
        meta(
            Some("str"),
            Some("removes trailing whitespace from a string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.to_upper".to_string(),
        meta(
            Some("str"),
            Some("returns an uppercase copy of a string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.to_lower".to_string(),
        meta(
            Some("str"),
            Some("returns a lowercase copy of a string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.replace".to_string(),
        meta(
            Some("str"),
            Some("replaces occurrences of a substring"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.split".to_string(),
        meta(
            Some("str"),
            Some("splits a string on a separator into parts"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.starts_with".to_string(),
        meta(
            Some("str"),
            Some("reports whether a string starts with a prefix"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.ends_with".to_string(),
        meta(
            Some("str"),
            Some("reports whether a string ends with a suffix"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.repeat".to_string(),
        meta(Some("str"), Some("repeats a string n times"), None, None),
    );
    m.insert(
        "std.str.count".to_string(),
        meta(
            Some("str"),
            Some("counts non-overlapping occurrences of a substring"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.is_empty".to_string(),
        meta(
            Some("str"),
            Some("reports whether a string is empty"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.join".to_string(),
        meta(
            Some("str"),
            Some("joins an array of strings with a separator"),
            Some("std.vec.join"),
            None,
        ),
    );
    m.insert(
        "std.str.reverse".to_string(),
        meta(
            Some("str"),
            Some("returns a reversed copy of a string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.byte_len".to_string(),
        meta(
            Some("str"),
            Some("returns the byte length of a string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.ord".to_string(),
        meta(
            Some("str"),
            Some("returns the code point of a character at an index"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.chr".to_string(),
        meta(
            Some("str"),
            Some("returns the character for a code point"),
            None,
            None,
        ),
    );
    m.insert(
        "std.str.classify".to_string(),
        meta(
            Some("str"),
            Some("classifies each byte of a string"),
            None,
            None,
        ),
    );

    // ---- std.bytes ----
    m.insert(
        "std.bytes.len".to_string(),
        meta(
            Some("bytes"),
            Some("returns the number of bytes in a byte buffer"),
            Some("len"),
            None,
        ),
    );

    // ---- std.map ----
    m.insert(
        "std.map.len".to_string(),
        meta(
            Some("map"),
            Some("returns the number of entries in a dictionary"),
            Some("len"),
            None,
        ),
    );

    // ---- std.set ----
    m.insert(
        "std.set.len".to_string(),
        meta(
            Some("set"),
            Some("returns the number of elements in a set"),
            Some("len"),
            None,
        ),
    );

    // ---- std.csv ----
    m.insert(
        "std.csv.len".to_string(),
        meta(
            Some("csv"),
            Some("returns the number of rows in a CSV table"),
            Some("len"),
            None,
        ),
    );

    // ---- std.vec ----
    m.insert(
        "std.vec.push".to_string(),
        meta(
            Some("vec"),
            Some("appends an element to a vector"),
            None,
            None,
        ),
    );
    m.insert(
        "std.vec.pop".to_string(),
        meta(
            Some("vec"),
            Some("removes and returns the last element"),
            None,
            None,
        ),
    );
    m.insert(
        "std.vec.len".to_string(),
        meta(
            Some("vec"),
            Some("returns the number of elements"),
            None,
            None,
        ),
    );
    m.insert(
        "std.vec.map".to_string(),
        meta(
            Some("vec"),
            Some("maps a function over a vector's elements"),
            None,
            None,
        ),
    );
    m.insert(
        "std.vec.filter".to_string(),
        meta(
            Some("vec"),
            Some("keeps elements that satisfy a predicate"),
            None,
            None,
        ),
    );
    m.insert(
        "std.vec.zip".to_string(),
        meta(
            Some("vec"),
            Some("pairs elements of two vectors"),
            None,
            None,
        ),
    );

    // ---- std.fs ----
    m.insert(
        "std.fs.read".to_string(),
        meta(
            Some("fs"),
            Some("reads a file's contents as bytes"),
            None,
            None,
        ),
    );
    m.insert(
        "std.fs.write".to_string(),
        meta(Some("fs"), Some("writes bytes to a file"), None, None),
    );
    m.insert(
        "std.fs.delete".to_string(),
        meta(
            Some("fs"),
            Some("deletes the file at the given path"),
            None,
            None,
        ),
    );
    m.insert(
        "std.fs.exists".to_string(),
        meta(
            Some("fs"),
            Some("reports whether a path exists"),
            None,
            None,
        ),
    );
    m.insert(
        "std.fs.remove".to_string(),
        meta(
            Some("fs"),
            Some("removes a file or empty directory"),
            None,
            None,
        ),
    );
    m.insert(
        "std.fs.rename".to_string(),
        meta(
            Some("fs"),
            Some("renames or moves a file or directory"),
            None,
            None,
        ),
    );
    m.insert(
        "std.fs.read_dir".to_string(),
        meta(
            Some("fs"),
            Some("lists the entries in a directory"),
            None,
            None,
        ),
    );
    m.insert(
        "std.fs.cwd".to_string(),
        meta(
            Some("fs"),
            Some("returns the current working directory"),
            None,
            None,
        ),
    );

    // ---- std.math ----
    m.insert(
        "std.math.sin".to_string(),
        meta(
            Some("math"),
            Some("sine of an angle in radians"),
            None,
            None,
        ),
    );
    m.insert(
        "std.math.cos".to_string(),
        meta(
            Some("math"),
            Some("cosine of an angle in radians"),
            None,
            None,
        ),
    );
    m.insert(
        "std.math.tan".to_string(),
        meta(
            Some("math"),
            Some("tangent of an angle in radians"),
            None,
            None,
        ),
    );
    m.insert(
        "std.math.sqrt".to_string(),
        meta(Some("math"), Some("square root of a number"), None, None),
    );
    m.insert(
        "std.math.pow".to_string(),
        meta(Some("math"), Some("raises a number to a power"), None, None),
    );
    m.insert(
        "std.math.floor".to_string(),
        meta(Some("math"), Some("rounds a number down"), None, None),
    );
    m.insert(
        "std.math.ceil".to_string(),
        meta(Some("math"), Some("rounds a number up"), None, None),
    );
    m.insert(
        "std.math.round".to_string(),
        meta(
            Some("math"),
            Some("rounds a number to the nearest integer"),
            None,
            None,
        ),
    );
    m.insert(
        "std.math.abs".to_string(),
        meta(Some("math"), Some("absolute value of a number"), None, None),
    );
    m.insert(
        "std.math.min".to_string(),
        meta(Some("math"), Some("smaller of two numbers"), None, None),
    );
    m.insert(
        "std.math.max".to_string(),
        meta(Some("math"), Some("larger of two numbers"), None, None),
    );
    m.insert(
        "std.math.mean".to_string(),
        meta(
            Some("math"),
            Some("arithmetic mean of a float array"),
            Some("std.math.mean_f"),
            None,
        ),
    );
    m.insert(
        "std.math.random".to_string(),
        meta(Some("math"), Some("a random float in [0, 1)"), None, None),
    );
    m.insert(
        "std.math.PI".to_string(),
        meta(
            Some("math"),
            Some("the constant π"),
            None,
            Some(std::f64::consts::PI),
        ),
    );
    m.insert(
        "std.math.E".to_string(),
        meta(
            Some("math"),
            Some("the constant e"),
            None,
            Some(std::f64::consts::E),
        ),
    );
    m.insert(
        "std.math.TAU".to_string(),
        meta(
            Some("math"),
            Some("the constant τ"),
            None,
            Some(std::f64::consts::TAU),
        ),
    );
    m.insert(
        "std.math.SQRT_2".to_string(),
        meta(
            Some("math"),
            Some("the square root of 2"),
            None,
            Some(std::f64::consts::SQRT_2),
        ),
    );
    m.insert(
        "std.math.SQRT_1_2".to_string(),
        meta(
            Some("math"),
            Some("the square root of 1/2"),
            None,
            Some(std::f64::consts::FRAC_1_SQRT_2),
        ),
    );
    m.insert(
        "std.math.LN_2".to_string(),
        meta(
            Some("math"),
            Some("the natural log of 2"),
            None,
            Some(std::f64::consts::LN_2),
        ),
    );
    m.insert(
        "std.math.LN_10".to_string(),
        meta(
            Some("math"),
            Some("the natural log of 10"),
            None,
            Some(std::f64::consts::LN_10),
        ),
    );
    m.insert(
        "std.math.LOG10_E".to_string(),
        meta(
            Some("math"),
            Some("the base-10 log of e"),
            None,
            Some(std::f64::consts::LOG10_E),
        ),
    );
    m.insert(
        "std.math.LOG2_E".to_string(),
        meta(
            Some("math"),
            Some("the base-2 log of e"),
            None,
            Some(std::f64::consts::LOG2_E),
        ),
    );
    m.insert(
        "std.math.INF".to_string(),
        meta(Some("math"), Some("infinity"), None, Some(f64::INFINITY)),
    );
    m.insert(
        "std.math.NAN".to_string(),
        meta(Some("math"), Some("not a number"), None, Some(f64::NAN)),
    );

    // ---- std.json ----
    m.insert(
        "std.json.parse".to_string(),
        meta(
            Some("json"),
            Some("parses a JSON string into a value"),
            None,
            None,
        ),
    );
    m.insert(
        "std.json.stringify".to_string(),
        meta(
            Some("json"),
            Some("serializes a value to a JSON string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.json.get".to_string(),
        meta(
            Some("json"),
            Some("gets a field from a JSON object"),
            None,
            None,
        ),
    );
    m.insert(
        "std.json.as_str".to_string(),
        meta(
            Some("json"),
            Some("reads a JSON value as a string"),
            None,
            None,
        ),
    );
    m.insert(
        "std.json.as_int".to_string(),
        meta(
            Some("json"),
            Some("reads a JSON value as an integer"),
            None,
            None,
        ),
    );
    m.insert(
        "std.json.as_float".to_string(),
        meta(
            Some("json"),
            Some("reads a JSON value as a float"),
            None,
            None,
        ),
    );
    m.insert(
        "std.json.as_bool".to_string(),
        meta(
            Some("json"),
            Some("reads a JSON value as a boolean"),
            None,
            None,
        ),
    );

    // ---- std.http ----
    m.insert(
        "std.http.get".to_string(),
        meta(
            Some("http"),
            Some("performs an HTTP GET request"),
            None,
            None,
        ),
    );
    m.insert(
        "std.http.post".to_string(),
        meta(
            Some("http"),
            Some("performs an HTTP POST request"),
            None,
            None,
        ),
    );
    m.insert(
        "std.http.server".to_string(),
        meta(Some("http"), Some("creates an HTTP server"), None, None),
    );

    // ---- std.env ----
    m.insert(
        "std.env.cwd".to_string(),
        meta(
            Some("env"),
            Some("returns the current working directory"),
            None,
            None,
        ),
    );
    m.insert(
        "std.env.home_dir".to_string(),
        meta(
            Some("env"),
            Some("returns the user's home directory"),
            None,
            None,
        ),
    );
    m.insert(
        "std.env.tmp_dir".to_string(),
        meta(
            Some("env"),
            Some("returns the temporary directory"),
            None,
            None,
        ),
    );
    m.insert(
        "std.env.os".to_string(),
        meta(
            Some("env"),
            Some("returns the operating system name"),
            None,
            None,
        ),
    );
    m.insert(
        "std.env.arch".to_string(),
        meta(
            Some("env"),
            Some("returns the CPU architecture"),
            None,
            None,
        ),
    );

    // ---- std.time ----
    m.insert(
        "std.time.now_ms".to_string(),
        meta(
            Some("time"),
            Some("returns the current time in milliseconds"),
            Some("now_millis"),
            None,
        ),
    );
    m.insert(
        "std.time.now_millis".to_string(),
        meta(
            Some("time"),
            Some("returns the current time in milliseconds"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.now_secs".to_string(),
        meta(
            Some("time"),
            Some("returns the current time in seconds"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.now_utc".to_string(),
        meta(
            Some("time"),
            Some("returns the current UTC time as a DateTime"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.from_unix_secs".to_string(),
        meta(
            Some("time"),
            Some("builds a DateTime from unix seconds"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.to_unix_secs".to_string(),
        meta(
            Some("time"),
            Some("converts a DateTime to unix seconds"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.diff_secs".to_string(),
        meta(
            Some("time"),
            Some("returns the difference in seconds between two DateTimes"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.add_secs".to_string(),
        meta(Some("time"), Some("adds seconds to a DateTime"), None, None),
    );
    m.insert(
        "std.time.sleep".to_string(),
        meta(
            Some("time"),
            Some("sleeps for a Duration (yields green threads)"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.since".to_string(),
        meta(
            Some("time"),
            Some("signed wall-clock Duration from DateTime to now"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.until".to_string(),
        meta(
            Some("time"),
            Some("signed wall-clock Duration from now to DateTime"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.nanos".to_string(),
        meta(
            Some("time"),
            Some("builds a Duration from nanoseconds (saturating)"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.micros".to_string(),
        meta(
            Some("time"),
            Some("builds a Duration from microseconds (saturating)"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.millis".to_string(),
        meta(
            Some("time"),
            Some("builds a Duration from milliseconds (saturating)"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.secs".to_string(),
        meta(
            Some("time"),
            Some("builds a Duration from seconds (saturating)"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.minutes".to_string(),
        meta(
            Some("time"),
            Some("builds a Duration from minutes (saturating)"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.hours".to_string(),
        meta(
            Some("time"),
            Some("builds a Duration from hours (saturating)"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.as_nanos".to_string(),
        meta(
            Some("time"),
            Some("returns Duration as nanoseconds, truncated toward zero"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.as_micros".to_string(),
        meta(
            Some("time"),
            Some("returns Duration as microseconds, truncated toward zero"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.as_millis".to_string(),
        meta(
            Some("time"),
            Some("returns Duration as milliseconds, truncated toward zero"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.as_secs".to_string(),
        meta(
            Some("time"),
            Some("returns Duration as seconds, truncated toward zero"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.add".to_string(),
        meta(
            Some("time"),
            Some("saturating Duration addition"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.sub".to_string(),
        meta(
            Some("time"),
            Some("saturating Duration subtraction"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.mul".to_string(),
        meta(
            Some("time"),
            Some("saturating Duration scaling by int"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.div".to_string(),
        meta(
            Some("time"),
            Some("Duration divided by int (traps on zero)"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.abs".to_string(),
        meta(
            Some("time"),
            Some("absolute value of Duration (min saturates to max)"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.cmp".to_string(),
        meta(
            Some("time"),
            Some("compare two Durations (-1, 0, 1)"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.is_zero".to_string(),
        meta(Some("time"), Some("true when Duration is zero"), None, None),
    );
    m.insert(
        "Duration.is_negative".to_string(),
        meta(
            Some("time"),
            Some("true when Duration is negative"),
            None,
            None,
        ),
    );
    m.insert(
        "Duration.to_str".to_string(),
        meta(
            Some("time"),
            Some("format Duration as human-readable string (e.g. 1h30m, 1.5s)"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.instant".to_string(),
        meta(
            Some("time"),
            Some("reads the monotonic clock as an Instant"),
            None,
            None,
        ),
    );
    m.insert(
        "Instant.elapsed".to_string(),
        meta(
            Some("time"),
            Some("time elapsed since this Instant, never negative"),
            None,
            None,
        ),
    );
    m.insert(
        "Instant.sub".to_string(),
        meta(
            Some("time"),
            Some("signed difference between two Instants"),
            None,
            None,
        ),
    );
    m.insert(
        "Instant.add".to_string(),
        meta(
            Some("time"),
            Some("saturating Instant plus Duration (deadlines)"),
            None,
            None,
        ),
    );
    m.insert(
        "Instant.remaining".to_string(),
        meta(
            Some("time"),
            Some("time until this Instant, zero once passed"),
            None,
            None,
        ),
    );
    m.insert(
        "DateTime.to_map".to_string(),
        meta(
            Some("time"),
            Some("converts a DateTime to a {str: int} dict"),
            None,
            None,
        ),
    );
    m.insert(
        "DateTime.format_rfc3339".to_string(),
        meta(
            Some("time"),
            Some("formats a DateTime as RFC3339"),
            None,
            None,
        ),
    );
    m.insert(
        "DateTime.add_days".to_string(),
        meta(Some("time"), Some("adds days to a DateTime"), None, None),
    );
    m.insert(
        "DateTime.diff_days".to_string(),
        meta(
            Some("time"),
            Some("returns the difference in days between two DateTimes"),
            None,
            None,
        ),
    );
    m.insert(
        "DateTime.to_epoch_days".to_string(),
        meta(
            Some("time"),
            Some("converts a DateTime to epoch days"),
            None,
            None,
        ),
    );

    // ---- std.sys ----
    m.insert(
        "std.sys.os".to_string(),
        meta(
            Some("sys"),
            Some("returns the operating system name"),
            None,
            None,
        ),
    );
    m.insert(
        "std.sys.arch".to_string(),
        meta(
            Some("sys"),
            Some("returns the CPU architecture"),
            None,
            None,
        ),
    );
    m.insert(
        "std.sys.cpu_count".to_string(),
        meta(Some("sys"), Some("returns the number of CPUs"), None, None),
    );
    m.insert(
        "std.sys.hostname".to_string(),
        meta(Some("sys"), Some("returns the host name"), None, None),
    );

    // ---- std.crypto ----
    m.insert(
        "std.crypto.ed25519_keypair".to_string(),
        meta(
            Some("crypto"),
            Some("generates an Ed25519 key pair"),
            None,
            None,
        ),
    );
    m.insert(
        "std.crypto.ed25519_sign".to_string(),
        meta(
            Some("crypto"),
            Some("signs data with an Ed25519 key"),
            None,
            None,
        ),
    );
    m.insert(
        "std.crypto.ed25519_verify".to_string(),
        meta(
            Some("crypto"),
            Some("verifies an Ed25519 signature"),
            None,
            None,
        ),
    );
    m.insert(
        "std.crypto.rsa_keypair".to_string(),
        meta(
            Some("crypto"),
            Some("generates an RSA key pair"),
            None,
            None,
        ),
    );

    // ---- std.uuid ----
    m.insert(
        "std.uuid.v4".to_string(),
        meta(Some("uuid"), Some("generates a random v4 UUID"), None, None),
    );
    m.insert(
        "std.uuid.v7".to_string(),
        meta(
            Some("uuid"),
            Some("generates a time-ordered v7 UUID"),
            None,
            None,
        ),
    );

    // ---- std.log ----
    m.insert(
        "std.log.get_level".to_string(),
        meta(
            Some("log"),
            Some("returns the current log level"),
            None,
            None,
        ),
    );
    m.insert(
        "std.log.to_stderr".to_string(),
        meta(Some("log"), Some("sets log output to stderr"), None, None),
    );

    // ---- std.term ----
    m.insert(
        "std.term.enable_raw".to_string(),
        meta(
            Some("term"),
            Some("enables raw terminal input mode"),
            None,
            None,
        ),
    );
    m.insert(
        "std.term.disable_raw".to_string(),
        meta(
            Some("term"),
            Some("disables raw terminal input mode"),
            None,
            None,
        ),
    );
    m.insert(
        "std.term.read_key".to_string(),
        meta(Some("term"), Some("reads a single keypress"), None, None),
    );

    // ---- std.signal ----
    m.insert(
        "std.signal.run_pending".to_string(),
        meta(
            Some("signal"),
            Some("runs pending signal handlers"),
            None,
            None,
        ),
    );

    // ---- std.args ----
    m.insert(
        "std.args.parser".to_string(),
        meta(
            Some("args"),
            Some("builds a command-line argument parser"),
            None,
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
            None,
        ),
    );

    // ---- std.chan ----
    m.insert(
        "std.chan".to_string(),
        meta(
            Some("chan"),
            Some("creates a communication channel"),
            None,
            None,
        ),
    );

    // ---- std.env ----
    m.insert(
        "std.env.exe_path".to_string(),
        meta(Some("env"), Some("returns the executable path"), None, None),
    );
    m.insert(
        "std.env.user".to_string(),
        meta(
            Some("env"),
            Some("returns the current user name"),
            None,
            None,
        ),
    );

    // ---- std.json ----
    m.insert(
        "std.json.null".to_string(),
        meta(Some("json"), Some("the JSON null value"), None, None),
    );

    // ---- std.pty ----
    m.insert(
        "std.pty.open".to_string(),
        meta(Some("pty"), Some("opens a pseudo-terminal"), None, None),
    );

    // ---- std.sqlz ----
    m.insert(
        "std.sqlz.transaction".to_string(),
        meta(
            Some("sqlz"),
            Some("creates a database transaction"),
            None,
            None,
        ),
    );

    // ---- std.sys ----
    m.insert(
        "std.sys.avail_mem".to_string(),
        meta(
            Some("sys"),
            Some("returns the available memory"),
            None,
            None,
        ),
    );
    m.insert(
        "std.sys.total_mem".to_string(),
        meta(Some("sys"), Some("returns the total memory"), None, None),
    );

    // ---- std.term ----
    m.insert(
        "std.term.flush".to_string(),
        meta(
            Some("term"),
            Some("flushes the terminal output"),
            None,
            None,
        ),
    );
    m.insert(
        "std.term.get_size".to_string(),
        meta(Some("term"), Some("returns the terminal size"), None, None),
    );
    m.insert(
        "std.term.is_tty".to_string(),
        meta(
            Some("term"),
            Some("reports whether the terminal is a TTY"),
            None,
            None,
        ),
    );

    // ---- std.test ----
    m.insert(
        "std.test.assert_contains".to_string(),
        meta(
            Some("test"),
            Some("asserts a string contains a substring"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.assert_ends_with".to_string(),
        meta(
            Some("test"),
            Some("asserts a string ends with a suffix"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.assert_gt".to_string(),
        meta(
            Some("test"),
            Some("asserts the first value is greater"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.assert_is_err".to_string(),
        meta(
            Some("test"),
            Some("asserts a value is an error"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.assert_is_none".to_string(),
        meta(Some("test"), Some("asserts a value is none"), None, None),
    );
    m.insert(
        "std.test.assert_is_ok".to_string(),
        meta(Some("test"), Some("asserts a value is ok"), None, None),
    );
    m.insert(
        "std.test.assert_is_some".to_string(),
        meta(Some("test"), Some("asserts a value is some"), None, None),
    );
    m.insert(
        "std.test.assert_len".to_string(),
        meta(
            Some("test"),
            Some("asserts a value has the expected length"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.assert_lt".to_string(),
        meta(
            Some("test"),
            Some("asserts the first value is less"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.assert_snapshot".to_string(),
        meta(
            Some("test"),
            Some("asserts a value matches a snapshot"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.assert_starts_with".to_string(),
        meta(
            Some("test"),
            Some("asserts a string starts with a prefix"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.black_box".to_string(),
        meta(
            Some("test"),
            Some("prevents optimizer from eliminating a value"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.free_port".to_string(),
        meta(
            Some("test"),
            Some("finds an available network port"),
            None,
            None,
        ),
    );
    m.insert(
        "std.test.tmp_dir".to_string(),
        meta(
            Some("test"),
            Some("returns a temporary directory path"),
            None,
            None,
        ),
    );

    // ---- std.time ----
    m.insert(
        "std.time.monotonic_nanos".to_string(),
        meta(
            Some("time"),
            Some("returns the monotonic clock in nanoseconds"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.now_micros".to_string(),
        meta(
            Some("time"),
            Some("returns the current time in microseconds"),
            None,
            None,
        ),
    );
    m.insert(
        "std.time.now_nanos".to_string(),
        meta(
            Some("time"),
            Some("returns the current time in nanoseconds"),
            None,
            None,
        ),
    );

    // ── Deprecated: type-specific map/set variants (removed) ──────────────
    // `map.get_str`/`keys_str`/`values_str`/`merge_str` → generic `map.get_or`/`keys`/`values`/`merge`
    // `set.*_int` → generic `set.*` (str element type).
    m.insert(
        "std.map.get_str".to_string(),
        meta(
            Some("map"),
            Some("deprecated; use map.get_or instead"),
            Some("map.get_or"),
            None,
        ),
    );
    m.insert(
        "std.map.keys_str".to_string(),
        meta(
            Some("map"),
            Some("deprecated; use map.keys instead"),
            Some("map.keys"),
            None,
        ),
    );
    m.insert(
        "std.map.values_str".to_string(),
        meta(
            Some("map"),
            Some("deprecated; use map.values instead"),
            Some("map.values"),
            None,
        ),
    );
    m.insert(
        "std.map.merge_str".to_string(),
        meta(
            Some("map"),
            Some("deprecated; use map.merge instead"),
            Some("map.merge"),
            None,
        ),
    );
    m.insert(
        "std.set.has_int".to_string(),
        meta(
            Some("set"),
            Some("deprecated; use set.has instead"),
            Some("set.has"),
            None,
        ),
    );
    m.insert(
        "std.set.insert_int".to_string(),
        meta(
            Some("set"),
            Some("deprecated; use set.insert instead"),
            Some("set.insert"),
            None,
        ),
    );
    m.insert(
        "std.set.remove_int".to_string(),
        meta(
            Some("set"),
            Some("deprecated; use set.remove instead"),
            Some("set.remove"),
            None,
        ),
    );
    m.insert(
        "std.set.union_int".to_string(),
        meta(
            Some("set"),
            Some("deprecated; use set.union instead"),
            Some("set.union"),
            None,
        ),
    );
    m.insert(
        "std.set.intersect_int".to_string(),
        meta(
            Some("set"),
            Some("deprecated; use set.intersect instead"),
            Some("set.intersect"),
            None,
        ),
    );

    // ── Deprecated: std.property → std.testing.property ───────────────────
    m.insert(
        "std.property.seed".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.seed"),
            None,
        ),
    );
    m.insert(
        "std.property.norm_state".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.norm_state"),
            None,
        ),
    );
    m.insert(
        "std.property.step".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.step"),
            None,
        ),
    );
    m.insert(
        "std.property.stream".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.stream"),
            None,
        ),
    );
    m.insert(
        "std.property.int_in".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.int_in"),
            None,
        ),
    );
    m.insert(
        "std.property.pick".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.pick"),
            None,
        ),
    );
    m.insert(
        "std.property.boolean".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.boolean"),
            None,
        ),
    );
    m.insert(
        "std.property.alpha_char".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.alpha_char"),
            None,
        ),
    );
    m.insert(
        "std.property.alpha_str".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.alpha_str"),
            None,
        ),
    );
    m.insert(
        "std.property.shrink_int".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.shrink_int"),
            None,
        ),
    );
    m.insert(
        "std.property.shrink_str".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.shrink_str"),
            None,
        ),
    );
    m.insert(
        "std.property.shrink_value".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.shrink_value"),
            None,
        ),
    );
    m.insert(
        "std.property.check".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.check"),
            None,
        ),
    );
    m.insert(
        "std.property.for_all_int".to_string(),
        meta(
            Some("property"),
            Some("deprecated; use std.testing.property instead"),
            Some("std.testing.property.for_all_int"),
            None,
        ),
    );

    m
}

fn meta(
    module: Option<&'static str>,
    description: Option<&'static str>,
    replaced_by: Option<&'static str>,
    const_value: Option<f64>,
) -> StdMeta {
    StdMeta {
        description,
        module,
        replaced_by,
        const_value,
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

    #[test]
    fn meta_for_const_values() {
        let pi = meta_for("std.math.PI").expect("std.math.PI should have metadata");
        assert_eq!(
            pi.const_value,
            Some(std::f64::consts::PI),
            "PI const value should match"
        );
        let e = meta_for("std.math.E").expect("std.math.E should have metadata");
        assert_eq!(e.const_value, Some(std::f64::consts::E));
        let sin = meta_for("std.math.sin").expect("std.math.sin should have metadata");
        assert_eq!(sin.const_value, None, "sin is a function, not a const");
    }

    #[test]
    fn meta_for_short_spelling_const() {
        let by_canonical = meta_for("std.math.PI").expect("canonical");
        let by_short = meta_for("math.PI").expect("short spelling");
        assert_eq!(by_canonical, by_short);
    }
}
