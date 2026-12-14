# ZZ Error Code Reference

ZZ uses stable error codes (`Z0001`, `Z0002`, ...) on every diagnostic.
Codes appear in:

- `zz check` text output: `error: Z0001: undefined variable ...`
- `zz check --format json`: `"code": "Z0001"` on each diagnostic
- `zz explain Z0001`: detailed description with bad/fixed examples

## Code index

| Code | Title |
|------|-------|
| Z0001 | undefined variable |
| Z0002 | type mismatch |
| Z0003 | generic bound violation |
| Z0004 | non-exhaustive match |
| Z0005 | unreachable match arm |
| Z0006 | missing return |
| Z0007 | use before initialization |
| Z0008 | index out of bounds |
| Z0009 | division by zero |
| Z0010 | unknown field |
| Z0011 | index operation on incompatible type |
| Z0012 | unknown struct |
| Z0013 | unknown variant |
| Z0014 | control flow outside of context |
| Z0015 | expected boolean |
| Z0016 | http.request has no field |
| Z0017 | cannot assign to immutable variable |
| Z0018 | cannot assign to field of non-struct |
| Z0019 | unknown parameter or named argument |
| Z0020 | unknown function or method |
| Z0021 | call arity error |
| Z0022 | pattern argument error |
| Z0023 | link directive error |
| Z0024 | question mark on non-Result type |
| Z0025 | duplicate definition |
| Z0026 | generic bound violation |
| Z0027 | enum or struct initialization error |
| Z0028 | type inference failed |
| Z0029 | deprecated trait bound |
| Z0030 | no such member on namespace |
| Z0031 | deprecated API usage |
| Z0032 | field access on non-struct value |
| Z0033 | cannot slice value of this type |
| Z0034 | cannot iterate value of this type |
| Z0035 | cannot compare values of different types |
| Z0036 | invalid operand for unary operator |
| Z0050 | `state` used outside module level |
| Z0051 | `state` holds closure/function type |
| Z0052 | read of `state` before init |
| Z0053 | non-whitelisted native or user call in auto-atomic statement |
| Z0054 | blocking call inside `atomic { }` |
| Z0055 | check-then-act on `state` |
| Z0056 | plain global reachable from a task |
| Z0057 | yield/block while atomic depth > 0 |
| Z0058 | state reads in one statement separated by a call |
| Z0077 | deferred generic bound not satisfied |

The authoritative list (with descriptions and before/after examples) is
`ALL_ERROR_CODES` in `crates/zz_diag_core/src/lib.rs`; `zz explain` reads
from it.

## Examples

```sh
# Explain a specific code
zz explain Z0001

# List all codes
zz explain
```

## Adding a new code

1. Add an entry to `ERROR_CATALOG` in `crates/zz_diag_core/src/lib.rs` with a unique code number.
2. Add `.with_code(ErrorCode(N))` to the diagnostic emission site(s) in the checker.
3. Run `zz explain ZNNNN` to verify the entry renders correctly.
4. The test `error_codes_have_explanations` in `crates/zz_cli/tests/e2e.rs` verifies every catalog entry has a description, bad example, and fixed example.
