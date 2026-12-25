//! Single declarative source of truth for the ZZ standard library.
//!
//! The signature table lives in [`table`]; `zz_stdlib` (checker signatures)
//! and, from PR 1b, the AOT FFI/`native_impl` tables derive from this crate.
//! Keeping the table in a leaf crate that depends only on `zz_checker`
//! avoids any dependency cycle with `zz_stdlib` / `zz_codegen_ffi`.
//!
//! Regenerate the derived files with:
//! `cargo run -p zz_stdlib_meta --bin regen` (or `-- --check` in CI).

use std::collections::HashMap;

use zz_checker::FuncSig;

pub mod c_impl;
pub mod ffi_impl;
pub mod inventory;
pub mod table;

pub use c_impl::native_impl;
pub use ffi_impl::{ffi_decl, ffi_impl};

/// Build the complete stdlib signature table.
///
/// One fresh `HashMap` per call; callers (e.g. `zz_stdlib::stdlib_funcs_cached`)
/// cache it.
pub fn build() -> HashMap<String, FuncSig> {
    table::build()
}

#[cfg(test)]
mod tests {
    /// `table::build` panics on a duplicate qualified name (see `table::Table`).
    /// Calling it here makes that lockstep invariant part of `cargo test`.
    #[test]
    fn table_builds_without_duplicates() {
        let rows = crate::build();
        assert!(
            rows.len() > 300,
            "unexpectedly small stdlib table: {} rows",
            rows.len()
        );
        // Spot-check the three shapes the table must always carry:
        // bare builtin, canonical `std.*`, and a generic signature.
        assert!(rows.contains_key("print"));
        assert!(rows.contains_key("std.str.length"));
        assert_eq!(rows["std.vec.push"].generics, vec!["T"]);
    }

    /// The inventory is the committed tier classification. Every signature
    /// must get exactly one tier; a missing entry means a new stdlib function
    /// landed without saying where (and how) it is implemented.
    #[test]
    fn inventory_covers_every_signature() {
        let mut missing: Vec<String> = crate::build()
            .keys()
            .filter(|name| crate::inventory::tier_of(name).is_none())
            .cloned()
            .collect();
        missing.sort();
        assert!(
            missing.is_empty(),
            "unclassified stdlib entries (add to inventory): {missing:?}"
        );
    }

    /// Committed snapshot of the CRuntime tier: the duplicated-semantics
    /// tier where every native lives twice (Rust VM body + C twin) and is
    /// kept in lockstep by hand. Policy: new stdlib defaults to PureZz or
    /// FfiStaticlib — CRuntime additions require a benchmark justification
    /// plus a baseline edit here, in the same PR. Shrinking (migrating
    /// entries out) is encouraged: just remove the names.
    const CRUNTIME_BASELINE: &[&str] = &[
        "__zz_io_format",
        "__zz_io_print_args",
        "__zz_io_print_one",
        "__zz_io_println_one",
        "__zz_io_stdin_read_line",
        "__zz_io_stdout_flush",
        "__zz_io_stdout_write",
        "assert",
        "clone",
        "dbg",
        "fail",
        "float",
        "int",
        "len",
        "option.expect",
        "option.unwrap",
        "option.unwrap_or",
        "range",
        "result.expect",
        "result.unwrap",
        "result.unwrap_or",
        "std.bytes.finish",
        "std.bytes.len",
        "std.bytes.to_ints",
        "std.bytes.to_str",
        "std.cell.drop",
        "std.cell.get",
        "std.cell.new",
        "std.cell.set",
        "std.chan",
        "std.chan.close",
        "std.chan.recv",
        "std.chan.recv_batch",
        "std.chan.send",
        "std.chan.send_batch",
        "std.chan.try_recv",
        "std.chan.try_send",
        "std.encoding.base64_decode",
        "std.encoding.base64_encode",
        "std.encoding.hex_decode",
        "std.encoding.hex_encode",
        "std.encoding.url_decode",
        "std.encoding.url_encode",
        "std.env.arch",
        "std.env.args",
        "std.env.cwd",
        "std.env.exe_path",
        "std.env.get",
        "std.env.home_dir",
        "std.env.os",
        "std.env.remove",
        "std.env.set",
        "std.env.set_cwd",
        "std.env.tmp_dir",
        "std.env.user",
        "std.env.var",
        "std.env.vars",
        "std.fs.append",
        "std.fs.append_at",
        "std.fs.basename",
        "std.fs.close",
        "std.fs.copy",
        "std.fs.dirname",
        "std.fs.embedfs",
        "std.fs.exists",
        "std.fs.exists_at",
        "std.fs.extension",
        "std.fs.flush",
        "std.fs.is_absolute",
        "std.fs.is_dir",
        "std.fs.is_dir_at",
        "std.fs.is_file",
        "std.fs.is_file_at",
        "std.fs.is_generated",
        "std.fs.join",
        "std.fs.memfs",
        "std.fs.mkdir",
        "std.fs.mkdir_all",
        "std.fs.mkdir_all_at",
        "std.fs.move",
        "std.fs.normalize",
        "std.fs.open",
        "std.fs.osfs",
        "std.fs.read",
        "std.fs.read_bytes",
        "std.fs.read_bytes_at",
        "std.fs.read_chunk",
        "std.fs.read_chunk_bytes",
        "std.fs.read_dir",
        "std.fs.read_dir_at",
        "std.fs.read_to_string_at",
        "std.fs.remove",
        "std.fs.remove_dir_all",
        "std.fs.remove_file_at",
        "std.fs.scan_counts",
        "std.fs.seek",
        "std.fs.stat",
        "std.fs.tarfs",
        "std.fs.walk_dir",
        "std.fs.write",
        "std.fs.write_at",
        "std.fs.write_chunk",
        "std.http.body_bytes",
        "std.http.body_form",
        "std.http.body_json",
        "std.http.delete",
        "std.http.fetch",
        "std.http.fetch_insecure",
        "std.http.get",
        "std.http.handle",
        "std.http.header",
        "std.http.headers",
        "std.http.hijack",
        "std.http.json",
        "std.http.listen",
        "std.http.listen_cfg",
        "std.http.listen_tls",
        "std.http.listen_tls_cfg",
        "std.http.log",
        "std.http.param",
        "std.http.pipe",
        "std.http.pipe_post",
        "std.http.post",
        "std.http.post_json",
        "std.http.put",
        "std.http.query",
        "std.http.rate_limit",
        "std.http.respond",
        "std.http.route",
        "std.http.route_delete",
        "std.http.route_get",
        "std.http.route_post",
        "std.http.route_put",
        "std.http.serve_dir",
        "std.http.serve_dir_at",
        "std.http.server",
        "std.http.status",
        "std.http.test",
        "std.http.test_req",
        "std.http.text",
        "std.http.with_headers",
        "std.json.array_push",
        "std.json.as_bool",
        "std.json.as_float",
        "std.json.as_int",
        "std.json.as_str",
        "std.json.deep_get",
        "std.json.get",
        "std.json.has",
        "std.json.keys",
        "std.json.len",
        "std.json.merge",
        "std.json.null",
        "std.json.parse",
        "std.json.pretty",
        "std.json.stringify",
        "std.json.type",
        "std.math.E",
        "std.math.INF",
        "std.math.NAN",
        "std.math.PI",
        "std.math.TAU",
        "std.math.acos",
        "std.math.asin",
        "std.math.atan",
        "std.math.ceil",
        "std.math.clamp",
        "std.math.cos",
        "std.math.exp",
        "std.math.floor",
        "std.math.log",
        "std.math.log10",
        "std.math.pow",
        "std.math.sin",
        "std.math.sqrt",
        "std.math.tan",
        "std.net.accept",
        "std.net.close",
        "std.net.local_addr",
        "std.net.peer_addr",
        "std.net.read",
        "std.net.read_bytes",
        "std.net.read_exact",
        "std.net.read_line",
        "std.net.set_read_timeout",
        "std.net.set_write_timeout",
        "std.net.shutdown",
        "std.net.tcp_accept",
        "std.net.tcp_connect",
        "std.net.tcp_listen",
        "std.net.tcp_read",
        "std.net.tcp_read_bytes",
        "std.net.tcp_read_exact",
        "std.net.tcp_readline",
        "std.net.tcp_shutdown",
        "std.net.tcp_write",
        "std.net.tcp_write_bytes",
        "std.net.write",
        "std.net.write_bytes",
        "std.sqlz.close",
        "std.sqlz.exec",
        "std.sqlz.mysql.close",
        "std.sqlz.mysql.connect",
        "std.sqlz.mysql.exec",
        "std.sqlz.mysql.query",
        "std.sqlz.open",
        "std.sqlz.postgres.close",
        "std.sqlz.postgres.connect",
        "std.sqlz.postgres.exec",
        "std.sqlz.postgres.query",
        "std.sqlz.query",
        "std.str.byte_len",
        "std.str.bytes",
        "std.str.chr",
        "std.str.classify",
        "std.str.contains",
        "std.str.count",
        "std.str.count_in",
        "std.str.ends_with",
        "std.str.ends_with_at",
        "std.str.find",
        "std.str.find_in",
        "std.str.join",
        "std.str.length",
        "std.str.ord",
        "std.str.replace",
        "std.str.rfind",
        "std.str.rfind_in",
        "std.str.split",
        "std.str.starts_with",
        "std.str.starts_with_at",
        "std.str.to_lower",
        "std.str.to_upper",
        "std.str.trim",
        "std.str.trim_end",
        "std.str.trim_span",
        "std.str.trim_start",
        "std.task.join",
        "std.task.spawn",
        "std.task.try_join",
        "std.test.assert_approx_eq",
        "std.test.assert_contains",
        "std.test.assert_ends_with",
        "std.test.assert_eq",
        "std.test.assert_gt",
        "std.test.assert_is_err",
        "std.test.assert_is_none",
        "std.test.assert_is_ok",
        "std.test.assert_is_some",
        "std.test.assert_len",
        "std.test.assert_lt",
        "std.test.assert_ne",
        "std.test.assert_snapshot",
        "std.test.assert_starts_with",
        "std.test.black_box",
        "std.test.free_port",
        "std.test.tmp_dir",
        "std.time.now_ms",
        "std.time.sleep_ms",
        "std.vec.contains",
        "std.vec.enumerate",
        "std.vec.filter",
        "std.vec.insert",
        "std.vec.join",
        "std.vec.len",
        "std.vec.map",
        "std.vec.pop",
        "std.vec.push",
        "std.vec.remove",
        "std.vec.reverse",
        "std.vec.sort",
        "std.vec.sort_by",
        "std.vec.sort_by_desc",
        "std.vec.sort_key",
        "std.vec.zip",
        "str",
        "typeof",
        "upgrade",
        "weak",
    ];

    /// The CRuntime tier is the expensive one. This gate makes tier churn
    /// visible: the tier's name set is compared against the committed
    /// baseline, so any entry moving in or out of CRuntime requires
    /// editing this list — and shows up as a reviewable diff.
    #[test]
    fn cruntime_tier_matches_baseline() {
        let mut actual: Vec<String> = crate::inventory::rows()
            .into_iter()
            .filter(|r| r.tier == crate::inventory::Tier::CRuntime)
            .map(|r| r.name)
            .collect();
        actual.sort();
        let mut expected: Vec<String> = CRUNTIME_BASELINE.iter().map(|s| s.to_string()).collect();
        expected.sort();
        let joined = actual.join("\n");
        assert_eq!(
            actual, expected,
            "CRuntime tier drifted from the committed baseline.\n\
             Newly CRuntime entries duplicate semantics in Rust and C — \
             benchmark-justify or move them to PureZz/FfiStaticlib (and \
             regenerate). Entries vanished from CRuntime: shrink the \
             baseline. Current tier contents:\n{joined}"
        );
    }

    /// Every important stdlib signature should have a metadata row so
    /// suggestions can say what the function does. This checks a curated
    /// subset of the most commonly used entries.
    #[test]
    fn meta_covers_every_signature() {
        let important: &[&str] = &[
            // Bare builtins
            "print",
            "println",
            "input",
            "len",
            "range",
            // std.str
            "std.str.length",
            "std.str.contains",
            "std.str.find",
            "std.str.rfind",
            "std.str.trim",
            "std.str.trim_start",
            "std.str.trim_end",
            "std.str.to_upper",
            "std.str.to_lower",
            "std.str.replace",
            "std.str.split",
            "std.str.starts_with",
            "std.str.ends_with",
            "std.str.repeat",
            "std.str.count",
            "std.str.is_empty",
            "std.str.reverse",
            "std.str.byte_len",
            "std.str.ord",
            "std.str.chr",
            "std.str.classify",
            // std.vec
            "std.vec.push",
            "std.vec.pop",
            "std.vec.len",
            "std.vec.map",
            "std.vec.filter",
            "std.vec.zip",
            // std.fs
            "std.fs.read",
            "std.fs.write",
            "std.fs.delete",
            "std.fs.exists",
            "std.fs.remove",
            "std.fs.rename",
            "std.fs.read_dir",
            "std.fs.cwd",
            // std.math
            "std.math.sin",
            "std.math.cos",
            "std.math.tan",
            "std.math.sqrt",
            "std.math.pow",
            "std.math.floor",
            "std.math.ceil",
            "std.math.round",
            "std.math.abs",
            "std.math.min",
            "std.math.max",
            "std.math.random",
            "std.math.PI",
            "std.math.E",
            // std.json
            "std.json.parse",
            "std.json.stringify",
            "std.json.get",
            "std.json.as_str",
            "std.json.as_int",
            "std.json.as_float",
            "std.json.as_bool",
            // std.http
            "std.http.get",
            "std.http.post",
            "std.http.server",
            // std.env
            "std.env.cwd",
            "std.env.home_dir",
            "std.env.tmp_dir",
            "std.env.os",
            "std.env.arch",
            // std.time
            "std.time.now_ms",
            "std.time.sleep_ms",
            // std.sys
            "std.sys.os",
            "std.sys.arch",
            "std.sys.cpu_count",
            "std.sys.hostname",
            // std.crypto
            "std.crypto.ed25519_keypair",
            "std.crypto.ed25519_sign",
            "std.crypto.ed25519_verify",
            "std.crypto.rsa_keypair",
            // std.uuid
            "std.uuid.v4",
            "std.uuid.v7",
            // std.log
            "std.log.get_level",
            "std.log.to_stderr",
            // std.term
            "std.term.enable_raw",
            "std.term.disable_raw",
            "std.term.read_key",
            // std.args
            "std.args.parser",
            // std.process
            "std.process.pid",
        ];
        let meta_table = zz_checker::stdlib_meta();
        let mut missing: Vec<&str> = Vec::new();
        for &name in important {
            if meta_table.get(name).is_none() {
                missing.push(name);
            }
        }
        missing.sort();
        assert!(
            missing.is_empty(),
            "important stdlib entries missing metadata (add to meta.rs): {missing:?}"
        );
    }
}
