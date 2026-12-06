//! Embedded-C native resolution (delegates to `zz_stdlib_meta`).
//!
//! The table itself lives in `zz_stdlib_meta::c_impl`, next to the signature
//! and FFI tables, so the AOT glue is maintained in one crate. This module
//! keeps the historical `zz_codegen_ffi::natives` path and the combined
//! "has a callable implementation" predicate.

pub use crate::generated::native_impl;

/// Whether a reachable native has a callable implementation.
///
/// Embedded-C natives resolve through [`native_impl`]; Rust-staticlib
/// natives (regex, crypto, ...) through [`crate::ffi_impl`]. Anything else
/// lowers to unit (documented MVP limitation).
///
/// Method dispatch and the callgraph record natives under their **bare**
/// method spelling (`str.contains`, `vec.len`), while [`native_impl`]
/// registers them under the canonical **`std.`-qualified** spelling
/// (`std.str.contains`, `std.vec.len`). A bare spelling counts as supported
/// when its qualified twin has an implementation, so dispatch can select it
/// and the caller can then resolve the `std.` spelling to its C symbol.
pub fn native_supported(name: &str) -> bool {
    if native_impl(name).is_some() || crate::ffi_impl(name).is_some() {
        return true;
    }
    // Bare method spellings (`str.contains`) resolve to their canonical
    // `std.` twin (`std.str.contains`) which carries the C implementation.
    if !name.starts_with("std.") {
        let qualified = format!("std.{name}");
        return native_impl(&qualified).is_some() || crate::ffi_impl(&qualified).is_some();
    }
    false
}
