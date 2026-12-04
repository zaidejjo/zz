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
