//! Pure-ZZ standard library: embedded `.zz` source files compiled once
//! and shared by both the bytecode VM and the native AOT codegen.
//!
//! Each `.zz` file is embedded at compile time via `include_str!` and
//! compiled to a [`TypedProgram`] at first use. The compiled programs
//! are cached in a `OnceLock` so the parse + type-check cost is paid
//! exactly once per process.

use std::collections::HashMap;
use std::sync::OnceLock;

use zz_checker::{FuncSig, StructSig, Type};
use zz_hir::TypedProgram;

/// Embedded pure-ZZ stdlib source files.
const STR_MOD_ZZ: &str = include_str!("../zz/str/mod.zz");
const MATH_SCALAR_ZZ: &str = include_str!("../zz/math/scalar.zz");
const MATH_INT_ZZ: &str = include_str!("../zz/math/int.zz");
const MATH_STATS_ZZ: &str = include_str!("../zz/math/stats.zz");
const MATH_LINALG_ZZ: &str = include_str!("../zz/math/linalg.zz");
const MATH_ROUNDING_ZZ: &str = include_str!("../zz/math/rounding.zz");
const MATH_LOG_ZZ: &str = include_str!("../zz/math/log.zz");
const MATH_TRIG_ZZ: &str = include_str!("../zz/math/trig.zz");
const MATH_MOD_ZZ: &str = include_str!("../zz/math/mod.zz");
const VEC_ZZ: &str = include_str!("../zz/collections/vec.zz");
const JSON_MOD_ZZ: &str = include_str!("../zz/json/mod.zz");
const REGEXP_MOD_ZZ: &str = include_str!("../zz/regexp/mod.zz");
const TIME_MOD_ZZ: &str = include_str!("../zz/time/mod.zz");
const ARGS_MOD_ZZ: &str = include_str!("../zz/args/mod.zz");
const COLORS_MOD_ZZ: &str = include_str!("../zz/colors/mod.zz");
const PATH_MOD_ZZ: &str = include_str!("../zz/path/mod.zz");
const HTTP_MOD_ZZ: &str = include_str!("../zz/http/mod.zz");
const MAP_ZZ: &str = include_str!("../zz/collections/map.zz");
const SET_ZZ: &str = include_str!("../zz/collections/set.zz");
const DEC_MOD_ZZ: &str = include_str!("../zz/dec/mod.zz");
const BYTES_MOD_ZZ: &str = include_str!("../zz/bytes/mod.zz");
const CSV_MOD_ZZ: &str = include_str!("../zz/csv/mod.zz");
const TEST_PROPERTY_MOD_ZZ: &str = include_str!("../zz/testing/property/mod.zz");
const IO_MOD_ZZ: &str = include_str!("../zz/io/mod.zz");
const IO_PRINT_ZZ: &str = include_str!("../zz/io/print.zz");
const IO_PRINTLN_ZZ: &str = include_str!("../zz/io/println.zz");
const IO_INPUT_ZZ: &str = include_str!("../zz/io/input.zz");
const ASSERT_ZZ: &str = include_str!("../zz/test/assert.zz");
const ASSERT_NE_ZZ: &str = include_str!("../zz/test/assert_ne.zz");
const ASSERT_APPROX_EQ_ZZ: &str = include_str!("../zz/test/assert_approx_eq.zz");
const ASSERT_CONTAINS_ZZ: &str = include_str!("../zz/test/assert_contains.zz");
const ASSERT_LEN_ZZ: &str = include_str!("../zz/test/assert_len.zz");
const ASSERT_IS_ZZ: &str = include_str!("../zz/test/assert_is.zz");

/// All embedded source files, in compilation order.
///
/// The qualified name is `std:<path relative to `crates/zz_stdlib/zz/>`,
/// e.g. `"std:math.mod.zz"` → `crates/zz_stdlib/zz/math/mod.zz`. This is the
/// single source of truth for which pure-ZZ modules exist; `zz_stdlib_native`
/// discovers the same set from disk so the precompiled archive stays in sync.
pub const ZZ_SOURCES: &[(&str, &str)] = &[
    ("std:str.mod.zz", STR_MOD_ZZ),
    ("std:math.scalar.zz", MATH_SCALAR_ZZ),
    ("std:math.int.zz", MATH_INT_ZZ),
    ("std:math.stats.zz", MATH_STATS_ZZ),
    ("std:math.linalg.zz", MATH_LINALG_ZZ),
    ("std:math.rounding.zz", MATH_ROUNDING_ZZ),
    ("std:math.log.zz", MATH_LOG_ZZ),
    ("std:math.trig.zz", MATH_TRIG_ZZ),
    ("std:math.mod.zz", MATH_MOD_ZZ),
    ("std:collections.vec.zz", VEC_ZZ),
    ("std:json.mod.zz", JSON_MOD_ZZ),
    ("std:regexp.mod.zz", REGEXP_MOD_ZZ),
    ("std:time.mod.zz", TIME_MOD_ZZ),
    ("std:args.mod.zz", ARGS_MOD_ZZ),
    ("std:colors.mod.zz", COLORS_MOD_ZZ),
    ("std:path.mod.zz", PATH_MOD_ZZ),
    ("std:http.mod.zz", HTTP_MOD_ZZ),
    ("std:collections.map.zz", MAP_ZZ),
    ("std:collections.set.zz", SET_ZZ),
    ("std:dec.mod.zz", DEC_MOD_ZZ),
    ("std:bytes.mod.zz", BYTES_MOD_ZZ),
    ("std:csv.mod.zz", CSV_MOD_ZZ),
    ("std:testing.property.mod.zz", TEST_PROPERTY_MOD_ZZ),
    ("std:io.mod.zz", IO_MOD_ZZ),
    ("std:io.print.zz", IO_PRINT_ZZ),
    ("std:io.println.zz", IO_PRINTLN_ZZ),
    ("std:io.input.zz", IO_INPUT_ZZ),
    ("std:test.assert.zz", ASSERT_ZZ),
    ("std:test.assert_ne.zz", ASSERT_NE_ZZ),
    ("std:test.assert_approx_eq.zz", ASSERT_APPROX_EQ_ZZ),
    ("std:test.assert_contains.zz", ASSERT_CONTAINS_ZZ),
    ("std:test.assert_len.zz", ASSERT_LEN_ZZ),
    ("std:test.assert_is.zz", ASSERT_IS_ZZ),
];

/// Compiled pure-ZZ stdlib programs, computed once.
static COMPILED: OnceLock<Vec<Result<TypedProgram, String>>> = OnceLock::new();

/// Per-program lazy slots: scoped runs compile only the programs in the
/// import closure instead of all modules (each `compile_one` is
/// independent — same global seeds, no cross-program state). Full-access
/// paths (`zz_stdlib_programs`, codegen) still compile everything once.
///
/// Each slot holds a `Result` so a compile error in one embedded
/// stdlib module is reported as a diagnostic instead of panicking the
/// process.
///
/// The vector is lazily sized to `ZZ_SOURCES.len()` so the number of
/// embedded modules can change without editing this declaration.
static SLOTS: OnceLock<Vec<OnceLock<Result<TypedProgram, String>>>> = OnceLock::new();

/// Compile (once) and borrow one embedded program by `ZZ_SOURCES` index.
///
/// Returns a `Result` so a compile error in one embedded stdlib module is
/// surfaced as a diagnostic instead of panicking the process.
fn program_at(idx: usize) -> &'static Result<TypedProgram, String> {
    let (name, source) = ZZ_SOURCES[idx];
    let slots = SLOTS.get_or_init(|| {
        (0..ZZ_SOURCES.len())
            .map(|_| OnceLock::new())
            .collect::<Vec<_>>()
    });
    slots[idx].get_or_init(|| {
        compile_one(
            name,
            source,
            &HashMap::new(),
            crate::funcs::stdlib_funcs_cached(),
            &HashMap::new(),
        )
    })
}

/// Parse, type-check, and build a [`TypedProgram`] from embedded `.zz` source.
///
/// `initial_funcs` and `initial_structs` provide the stdlib signatures so the
/// type checker can resolve native function calls within the `.zz` files.
fn compile_one(
    name: &str,
    source: &str,
    initial_bindings: &HashMap<String, Type>,
    initial_funcs: &HashMap<String, FuncSig>,
    initial_structs: &HashMap<String, StructSig>,
) -> Result<TypedProgram, String> {
    let parsed = zz_frontend::parse(source);
    if !parsed.errors.is_empty() {
        return Err(format!(
            "parse errors in pure-ZZ stdlib `{name}`: {:?}",
            parsed.errors
        ));
    }
    let res = zz_hir::build_program(
        &parsed.program,
        initial_bindings.clone(),
        initial_funcs.clone(),
        initial_structs.clone(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
    );
    let has_errors = res
        .diagnostics
        .iter()
        .any(|d| d.severity == zz_frontend::diag::Severity::Error);
    if has_errors {
        let msgs: Vec<_> = res
            .diagnostics
            .iter()
            .filter(|d| d.severity == zz_frontend::diag::Severity::Error)
            .map(|d| d.message.clone())
            .collect();
        return Err(format!(
            "type errors in pure-ZZ stdlib `{name}`: {}",
            msgs.join("; ")
        ));
    }
    Ok(res.program)
}

/// Compile all embedded pure-ZZ stdlib files.
///
/// The resulting [`TypedProgram`]s contain the original AST plus the resolved
/// type map. The VM executes them to populate the environment with the
/// compiled functions; AOT codegen lowers them to C.
/// Each element is a `Result` so a compile error in one module is reported
/// instead of panicking the process.
fn compile_all() -> Vec<Result<TypedProgram, String>> {
    (0..ZZ_SOURCES.len())
        .map(|idx| program_at(idx).clone())
        .collect()
}

/// Get the compiled pure-ZZ stdlib programs.
///
/// Returns a reference to a `Vec<Result<TypedProgram, String>>` that is
/// computed exactly once. Each element corresponds to one embedded `.zz`
/// file, in compilation order. An `Err` element means that module failed to
/// compile; callers must handle it rather than assuming every module
/// compiled successfully.
pub fn zz_stdlib_programs() -> &'static [Result<TypedProgram, String>] {
    COMPILED.get_or_init(compile_all)
}

/// Borrow one compiled program by `ZZ_SOURCES` index (compiles it on
/// first use). Scoped runs resolve indices via [`stdlib_program_closure`]
/// and touch only the needed slots — an import-free program compiles zero
/// stdlib sources. Returns `Err` if the module failed to compile.
pub fn zz_stdlib_program_at(idx: usize) -> &'static Result<TypedProgram, String> {
    program_at(idx)
}

/// Number of embedded pure-ZZ sources (indices `0..LEN` are valid).
pub fn zz_stdlib_program_count() -> usize {
    ZZ_SOURCES.len()
}

/// Function names declared by the embedded pure-ZZ stdlib (`name.join(".")`),
/// including `impl` methods. Parsed without type-checking so codegen can
/// classify standard-library symbols without compiling every stdlib program.
pub fn zz_stdlib_declared_func_names() -> &'static std::collections::HashSet<String> {
    static NAMES: OnceLock<std::collections::HashSet<String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = std::collections::HashSet::new();
        for (_, source) in ZZ_SOURCES {
            let parsed = zz_frontend::parse(source);
            for stmt in &parsed.program.stmts {
                match stmt {
                    zz_frontend::ast::Stmt::Func { name, .. } => {
                        names.insert(name.join("."));
                    }
                    zz_frontend::ast::Stmt::Impl { name, methods, .. } => {
                        let owner = name.join(".");
                        for method in methods {
                            if let zz_frontend::ast::Stmt::Func { name: mname, .. } = method {
                                names.insert(format!("{owner}.{}", mname.join(".")));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        names
    })
}

/// Direct runtime dependencies between pure-ZZ stdlib programs, by index
/// into [`ZZ_SOURCES`]: `PROGRAM_DEPS[P]` lists programs whose runtime
/// definitions P may call (e.g. `bytes` defines `str.*` helpers on top of
/// `vec` natives and `str` helpers).
///
/// Keep in sync with the sources: `stdlib_program_closure_covers_cross_calls`
/// extracts every dotted call from each source and fails on any edge this
/// table misses (over-inclusion is safe, under-inclusion breaks scoped runs).
const PROGRAM_DEPS: &[&[usize]] = &[
    &[],   // 0 str/mod.zz
    &[],   // 1 math/scalar.zz
    &[],   // 2 math/int.zz
    &[2],  // 3 math/stats.zz (mean_f calls math.sum in int.zz)
    &[6],  // 4 math/linalg.zz (magnitude calls math.sqrt in log.zz)
    &[],   // 5 math/rounding.zz
    &[],   // 6 math/log.zz
    &[6],  // 7 math/trig.zz (asin calls math.sqrt in log.zz)
    &[],   // 8 math/mod.zz (intentionally empty; all functions in split files)
    &[],   // 9 collections/vec.zz
    &[],   // 10 json/mod.zz
    &[],   // 11 regexp/mod.zz
    &[],   // 12 time/mod.zz
    &[],   // 13 args/mod.zz
    &[],   // 14 colors/mod.zz
    &[],   // 15 path/mod.zz
    &[],   // 16 http/mod.zz
    &[],   // 17 collections/map.zz
    &[],   // 18 collections/set.zz
    &[],   // 19 dec/mod.zz
    &[],   // 20 bytes/mod.zz
    &[10], // 21 csv/mod.zz (csv.to_json via json.parse_or_null)
    &[],   // 22 property/mod.zz (natives + builtins only)
    &[],   // 23 io/mod.zz (bare builtins; canonical module entry)
    &[],   // 24 io/print.zz (bare `print`; baseline builtin)
    &[],   // 25 io/println.zz (bare `println`; baseline builtin)
    &[],   // 26 io/input.zz (bare `input`; baseline builtin)
    &[],   // 27 test/assert.zz (bare `assert`; calls `__zz_fail_raw` native only)
    &[],   // 28 test/assert_ne.zz (calls `==` and `__zz_fail_raw` native only)
    &[],   // 29 test/assert_approx_eq.zz (float casts + inlined abs; natives only)
    &[0],  // 30 test/assert_contains.zz (calls str.* in str/mod.zz)
    &[],   // 31 test/assert_len.zz (calls `len` native only)
    &[],   // 32 test/assert_is.zz (calls `__zz_fail_raw` native only)
];

/// Programs defining bare baseline builtins (`print`/`println`/`input`).
/// These require no import, so every run links them.
const ALWAYS_LOADED: &[usize] = &[23, 24, 25, 26, 27];

/// Loader modules each program serves, by `ZZ_SOURCES` index. Used by
/// [`stdlib_program_closure`] WITHOUT compiling anything — compiling to
/// learn ownership would defeat scoped runs. Almost always the namespaces
/// the file declares (`bytes` also serves `str` builders; `args` serves
/// its module via the `ArgsParser` impl block).
/// `stdlib_program_ownership_table_exact` asserts every declared dotted
/// namespace is served and every served name is a real loader module.
const PROGRAM_MODULES: &[&[&str]] = &[
    &["str"],          // 0 str/mod.zz
    &["math"],         // 1 math/scalar.zz
    &["math"],         // 2 math/int.zz
    &["math"],         // 3 math/stats.zz
    &["math"],         // 4 math/linalg.zz
    &["math"],         // 5 math/rounding.zz
    &["math"],         // 6 math/log.zz
    &["math"],         // 7 math/trig.zz
    &[],               // 8 math/mod.zz (intentionally empty; split files serve "math")
    &["vec"],          // 9 collections/vec.zz
    &["json"],         // 10 json/mod.zz
    &["regexp"],       // 11 regexp/mod.zz
    &["time"],         // 12 time/mod.zz
    &["args"],         // 13 args/mod.zz
    &["colors"],       // 14 colors/mod.zz
    &["path"],         // 15 path/mod.zz
    &["http"],         // 16 http/mod.zz
    &["map"],          // 17 collections/map.zz
    &["set"],          // 18 collections/set.zz
    &["dec"],          // 19 dec/mod.zz
    &["bytes", "str"], // 20 bytes/mod.zz (also defines str builders)
    &["csv"],          // 21 csv/mod.zz
    &["testing"],      // 22 test/property/mod.zz (std.testing.property)
    &[],               // 23 io/mod.zz (bare builtins: no dotted namespace)
    &[],               // 24 io/print.zz
    &[],               // 25 io/println.zz
    &[],               // 26 io/input.zz
    &[],               // 27 test/assert.zz (bare `assert`: no dotted namespace)
    &["test"],         // 28 test/assert_ne.zz
    &["test"],         // 29 test/assert_approx_eq.zz
    &["test"],         // 30 test/assert_contains.zz
    &["test"],         // 31 test/assert_len.zz
    &["test"],         // 32 test/assert_is.zz
];

/// Look up the public structs defined by a stdlib module's compiled pure-ZZ
/// program, e.g. `stdlib_module_pub_structs("time")` → `DateTime`.
///
/// Returns `None` for native-only modules (like `sqlz`) that have no
/// compiled `.zz` source, or for modules that define no public structs.
pub fn stdlib_module_pub_structs(module: &str) -> Option<HashMap<String, StructSig>> {
    let idx = PROGRAM_MODULES
        .iter()
        .position(|names| names.contains(&module))?;
    let program = zz_stdlib_program_at(idx).as_ref().ok()?;
    Some(program.pub_structs.clone())
}

/// Dotted short names one program declares (`ns.name`), test oracle for
/// the cross-call audit and the serves-table check.
#[cfg(test)]
fn own_func_names(tp: &TypedProgram) -> Vec<String> {
    tp.program
        .stmts
        .iter()
        .filter_map(|s| match s {
            zz_frontend::ast::Stmt::Func { name, .. } => Some(name.join(".")),
            _ => None,
        })
        .collect()
}

/// Programs that must execute to serve the given loader-module namespaces:
/// every program defining one of the namespaces, plus the [`PROGRAM_DEPS`]
/// fixpoint (a program's runtime callees must run too). Sorted indices.
/// Unknown modules (native-only like `sqlz`) contribute nothing — natives
/// are always registered.
pub fn stdlib_program_closure(modules: &[String]) -> Vec<usize> {
    // Module → defining programs via the static ownership table (no
    // compilation — calling `zz_stdlib_programs()` here would compile all
    // fifteen sources on every run, defeating scoped execution).
    let mut need = vec![false; PROGRAM_MODULES.len()];
    for &idx in ALWAYS_LOADED {
        need[idx] = true;
    }
    for (idx, namespaces) in PROGRAM_MODULES.iter().enumerate() {
        if namespaces.iter().any(|ns| modules.iter().any(|m| m == ns)) {
            need[idx] = true;
        }
    }
    // Fixpoint over direct deps (15 nodes — trivial loop, no worklist).
    loop {
        let mut changed = false;
        for (idx, deps) in PROGRAM_DEPS.iter().enumerate() {
            if need[idx] {
                for &d in *deps {
                    if d < need.len() && !need[d] {
                        need[d] = true;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }
    need.iter()
        .enumerate()
        .filter_map(|(i, n)| n.then_some(i))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_pure_zz_stdlib() {
        let programs = zz_stdlib_programs();
        // Should have compiled sixteen modules (str, math, collections/vec,
        // json, regexp, time, args, colors, path, http, map, set, dec,
        // bytes, csv, testing.property). TOML lives as an external package (~/Projects/toml),
        // not in the stdlib.
        assert_eq!(
            programs.len(),
            ZZ_SOURCES.len(),
            "expected {} pure-ZZ stdlib modules",
            ZZ_SOURCES.len()
        );
        // Each module should compile. Empty modules (e.g. math/mod.zz, which
        // is a namespace entry with all functions in split files) have no
        // types — skip those; every other module must have resolved types.
        for (i, tp) in programs.iter().enumerate() {
            let tp = tp.as_ref().unwrap_or_else(|e| {
                panic!("stdlib module {i} failed to compile: {e}");
            });
            // Skip intentionally-empty modules (math/mod.zz: all functions
            // live in split files).
            let has_funcs = tp
                .program
                .stmts
                .iter()
                .any(|s| matches!(s, zz_frontend::ast::Stmt::Func { .. }));
            if !has_funcs {
                continue;
            }
            assert!(
                !tp.types.is_empty(),
                "module {i} should have resolved types"
            );
        }
    }

    #[test]
    fn declared_func_names_match_compiled_programs() {
        let mut expected = std::collections::HashSet::new();
        for program in zz_stdlib_programs().iter().flatten() {
            for stmt in &program.program.stmts {
                match stmt {
                    zz_frontend::ast::Stmt::Func { name, .. } => {
                        expected.insert(name.join("."));
                    }
                    zz_frontend::ast::Stmt::Impl { name, methods, .. } => {
                        let owner = name.join(".");
                        for method in methods {
                            if let zz_frontend::ast::Stmt::Func { name: mname, .. } = method {
                                expected.insert(format!("{owner}.{}", mname.join(".")));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(zz_stdlib_declared_func_names(), &expected);
    }

    #[test]
    fn pure_zz_str_has_expected_functions() {
        let programs = zz_stdlib_programs();
        let str_prog = programs[0].as_ref().unwrap_or_else(|e| {
            panic!("str module failed to compile: {e}");
        }); // str/mod.zz
        assert!(
            str_prog.funcs.contains_key("str.repeat"),
            "str.repeat should be defined"
        );
        assert!(
            str_prog.funcs.contains_key("std.str.count"),
            "std.str.count should be defined (canonical seed)"
        );
        assert!(
            str_prog.funcs.contains_key("str.is_empty"),
            "str.is_empty should be defined"
        );
        assert!(
            str_prog.funcs.contains_key("str.reverse"),
            "str.reverse should be defined"
        );
        assert!(
            str_prog.funcs.contains_key("str.pad_left"),
            "str.pad_left should be defined"
        );
        assert!(
            str_prog.funcs.contains_key("str.pad_right"),
            "str.pad_right should be defined"
        );
    }

    #[test]
    fn pure_zz_math_has_expected_functions() {
        let programs = zz_stdlib_programs();
        // math is split across 7 programs: scalar/int/stats/linalg/rounding/log/trig.
        let math_progs: Vec<&TypedProgram> = (1..=7)
            .map(|i| {
                programs[i].as_ref().unwrap_or_else(|e| {
                    panic!("math module {i} failed to compile: {e}");
                })
            })
            .collect();
        let has = |prog: &TypedProgram, name: &str| prog.funcs.contains_key(name);

        // scalar.zz (index 1)
        let scalar = math_progs[0];
        assert!(has(scalar, "math.abs"), "math.abs should be defined");
        assert!(has(scalar, "math.signum"), "math.signum should be defined");
        assert!(
            has(scalar, "math.is_even"),
            "math.is_even should be defined"
        );
        assert!(has(scalar, "math.is_odd"), "math.is_odd should be defined");
        assert!(has(scalar, "math.min"), "math.min should be defined");
        assert!(has(scalar, "math.max"), "math.max should be defined");
        assert!(has(scalar, "math.clamp"), "math.clamp should be defined");

        // int.zz (index 2)
        let int_prog = math_progs[1];
        assert!(has(int_prog, "math.sum"), "math.sum should be defined");
        assert!(
            has(int_prog, "math.product"),
            "math.product should be defined"
        );
        assert!(has(int_prog, "math.count"), "math.count should be defined");
        assert!(has(int_prog, "math.gcd"), "math.gcd should be defined");
        assert!(has(int_prog, "math.lcm"), "math.lcm should be defined");
        assert!(
            has(int_prog, "math.factorial"),
            "math.factorial should be defined"
        );
        assert!(has(int_prog, "math.isqrt"), "math.isqrt should be defined");

        // stats.zz (index 3)
        let stats = math_progs[2];
        assert!(has(stats, "math.min_arr"), "math.min_arr should be defined");
        assert!(has(stats, "math.max_arr"), "math.max_arr should be defined");
        assert!(has(stats, "math.mean_f"), "math.mean_f should be defined");
        assert!(
            has(stats, "math.median_f"),
            "math.median_f should be defined"
        );
        assert!(has(stats, "math.median"), "math.median should be defined");

        // linalg.zz (index 4)
        let linalg = math_progs[3];
        assert!(
            has(linalg, "math.dot_product"),
            "math.dot_product should be defined"
        );
        assert!(
            has(linalg, "math.magnitude"),
            "math.magnitude should be defined"
        );
        assert!(
            has(linalg, "math.matrix_mul"),
            "math.matrix_mul should be defined"
        );

        // rounding.zz (index 5)
        let rounding = math_progs[4];
        assert!(has(rounding, "math.floor"), "math.floor should be defined");
        assert!(has(rounding, "math.ceil"), "math.ceil should be defined");
        assert!(has(rounding, "math.trunc"), "math.trunc should be defined");
        assert!(has(rounding, "math.round"), "math.round should be defined");

        // log.zz (index 6)
        let log_prog = math_progs[5];
        assert!(has(log_prog, "math.sqrt"), "math.sqrt should be defined");
        assert!(has(log_prog, "math.log"), "math.log should be defined");
        assert!(has(log_prog, "math.log10"), "math.log10 should be defined");
        assert!(has(log_prog, "math.exp"), "math.exp should be defined");
        assert!(has(log_prog, "math.pow"), "math.pow should be defined");
        assert!(has(log_prog, "math.hypot"), "math.hypot should be defined");
        assert!(has(log_prog, "math.root"), "math.root should be defined");
        assert!(
            has(log_prog, "math.is_nan"),
            "math.is_nan should be defined"
        );
        assert!(
            has(log_prog, "math.is_inf"),
            "math.is_inf should be defined"
        );
        assert!(
            has(log_prog, "math.random"),
            "math.random should be defined"
        );
        assert!(
            has(log_prog, "math.rand_range"),
            "math.rand_range should be defined"
        );
        assert!(
            has(log_prog, "math.random_seed"),
            "math.random_seed should be defined"
        );
        assert!(
            has(log_prog, "math.random_seed_range"),
            "math.random_seed_range should be defined"
        );

        // trig.zz (index 7)
        let trig = math_progs[6];
        assert!(has(trig, "math.sin"), "math.sin should be defined");
        assert!(has(trig, "math.cos"), "math.cos should be defined");
        assert!(has(trig, "math.tan"), "math.tan should be defined");
        assert!(has(trig, "math.asin"), "math.asin should be defined");
        assert!(has(trig, "math.acos"), "math.acos should be defined");
        assert!(has(trig, "math.atan"), "math.atan should be defined");
        assert!(
            has(trig, "math.to_radians"),
            "math.to_radians should be defined"
        );
        assert!(
            has(trig, "math.to_degrees"),
            "math.to_degrees should be defined"
        );
        assert!(has(trig, "math.sin_deg"), "math.sin_deg should be defined");
        assert!(has(trig, "math.cos_deg"), "math.cos_deg should be defined");
        assert!(has(trig, "math.tan_deg"), "math.tan_deg should be defined");
    }

    #[test]
    fn pure_zz_vec_has_expected_functions() {
        let programs = zz_stdlib_programs();
        let vec_prog = programs[9]
            .as_ref()
            .expect("collections/vec module should compile"); // collections/vec.zz
        assert!(
            vec_prog.funcs.contains_key("vec.fold"),
            "vec.fold should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.sum"),
            "vec.sum should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.product"),
            "vec.product should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.min_val"),
            "vec.min_val should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.max_val"),
            "vec.max_val should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.concat"),
            "vec.concat should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.flatten"),
            "vec.flatten should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.index_of"),
            "vec.index_of should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.last_index_of"),
            "vec.last_index_of should be defined"
        );
        // Float aggregation
        assert!(
            vec_prog.funcs.contains_key("vec.sum_f"),
            "vec.sum_f should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.product_f"),
            "vec.product_f should be defined"
        );
        assert!(
            vec_prog.funcs.contains_key("vec.last_index_of"),
            "vec.last_index_of should be defined"
        );
    }

    #[test]
    fn pure_zz_regexp_has_expected_functions() {
        let programs = zz_stdlib_programs();
        let regexp_prog = programs[11]
            .as_ref()
            .unwrap_or_else(|e| panic!("regexp module failed to compile: {e}")); // regexp/mod.zz
        assert!(
            regexp_prog.funcs.contains_key("Regexp.new"),
            "Regexp.new should be defined"
        );
        assert!(
            regexp_prog.funcs.contains_key("regexp.is_email"),
            "regexp.is_email should be defined"
        );
    }

    #[test]
    fn pure_zz_time_has_duration() {
        let programs = zz_stdlib_programs();
        let time_prog = programs[12]
            .as_ref()
            .unwrap_or_else(|e| panic!("time module failed to compile: {e}")); // time/mod.zz
        for name in [
            "time.nanos",
            "time.micros",
            "time.millis",
            "time.secs",
            "time.minutes",
            "time.hours",
            "time.sleep",
        ] {
            assert!(
                time_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
        // Duration methods
        for name in [
            "Duration.as_nanos",
            "Duration.as_micros",
            "Duration.as_millis",
            "Duration.as_secs",
            "Duration.add",
            "Duration.sub",
            "Duration.mul",
            "Duration.div",
            "Duration.abs",
            "Duration.cmp",
            "Duration.is_zero",
            "Duration.is_negative",
            "Duration.to_str",
        ] {
            assert!(
                time_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
        // Instant
        for name in [
            "time.instant",
            "Instant.elapsed",
            "Instant.sub",
            "Instant.add",
            "Instant.remaining",
        ] {
            assert!(
                time_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
        // since/until
        for name in ["std.time.since", "std.time.until"] {
            assert!(
                time_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
    }

    #[test]
    fn pure_zz_path_has_helpers() {
        let programs = zz_stdlib_programs();
        let path_prog = programs[15]
            .as_ref()
            .unwrap_or_else(|e| panic!("path module failed to compile: {e}")); // path/mod.zz
        for name in [
            "path.join",
            "path.join_all",
            "path.normalize",
            "path.basename",
            "path.dirname",
            "path.is_absolute",
            "path.extension",
        ] {
            assert!(
                path_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
    }

    #[test]
    fn pure_zz_http_has_helpers() {
        let programs = zz_stdlib_programs();
        let http_prog = programs[16]
            .as_ref()
            .unwrap_or_else(|e| panic!("http module failed to compile: {e}")); // http/mod.zz
        for name in [
            "http.use",
            "http.ok",
            "http.created",
            "http.not_found",
            "http.redirect",
            "http.cors",
            "http.secure_headers",
            "http.secure_header_dict",
            "http.csrf_token",
            "http.csrf_check",
            "http.request_id",
        ] {
            assert!(
                http_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
    }

    #[test]
    fn pure_zz_args_has_parser() {
        let programs = zz_stdlib_programs();
        let args_prog = programs[13]
            .as_ref()
            .unwrap_or_else(|e| panic!("args module failed to compile: {e}")); // args/mod.zz
        assert!(
            args_prog.funcs.contains_key("ArgsParser.new"),
            "ArgsParser.new should be defined"
        );
    }

    #[test]
    fn pure_zz_new_modules_have_expected_functions() {
        let programs = zz_stdlib_programs();
        // map (collections/map.zz, index 17)
        let map_prog = programs[17]
            .as_ref()
            .expect("collections/map module should compile");
        for name in [
            "map.has",
            "map.get_or",
            "map.keys",
            "map.values",
            "map.merge",
            "map.remove",
        ] {
            assert!(
                map_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
        // set (collections/set.zz, index 18)
        let set_prog = programs[18]
            .as_ref()
            .expect("collections/set module should compile");
        for name in [
            "set.has",
            "set.insert",
            "set.union",
            "set.intersect",
            "set.diff",
        ] {
            assert!(
                set_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
        // dec (dec/mod.zz, index 19)
        let dec_prog = programs[19]
            .as_ref()
            .unwrap_or_else(|e| panic!("dec module failed to compile: {e}"));
        for name in ["dec.add", "dec.cmp", "dec.format", "dec.is_valid"] {
            assert!(
                dec_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
        // bytes builders (bytes/mod.zz, index 20)
        let bytes_prog = programs[20]
            .as_ref()
            .unwrap_or_else(|e| panic!("bytes module failed to compile: {e}"));
        for name in [
            "bytes.builder",
            "bytes.push_byte",
            "str.builder",
            "str.finish",
        ] {
            assert!(
                bytes_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
        // csv (csv/mod.zz, index 21)
        let csv_prog = programs[21]
            .as_ref()
            .unwrap_or_else(|e| panic!("csv module failed to compile: {e}"));
        for name in ["csv.parse", "csv.stringify", "csv.to_json", "csv.header"] {
            assert!(
                csv_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
        // testing.property (test/property/mod.zz, index 22)
        let prop_prog = programs[22]
            .as_ref()
            .expect("testing.property module should compile");
        for name in [
            "testing.property.seed",
            "testing.property.int_in",
            "testing.property.pick",
            "testing.property.boolean",
            "testing.property.alpha_str",
            "testing.property.shrink_int",
            "testing.property.check",
            "testing.property.for_all_int",
        ] {
            assert!(
                prop_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
    }

    #[test]
    fn pure_zz_colors_has_palette() {
        let programs = zz_stdlib_programs();
        let colors_prog = programs[14]
            .as_ref()
            .unwrap_or_else(|e| panic!("colors module failed to compile: {e}")); // colors/mod.zz
        for name in [
            "colors.red",
            "colors.green",
            "colors.blue",
            "colors.yellow",
            "colors.white",
            "colors.black",
            "colors.bg_blue",
            "colors.bold",
            "colors.dim",
            "colors.italic",
            "colors.underline",
            "colors.reset",
            "colors.strip",
            "colors.rgb",
            "colors.bg_rgb",
            "colors.hex",
            "colors.clamp255",
        ] {
            assert!(
                colors_prog.funcs.contains_key(name),
                "{name} should be defined"
            );
        }
    }

    /// `ns.name(` call sites in one source (best-effort tokenizer for the
    /// audit below — false positives only over-include, never unsound).
    fn dotted_calls(src: &str) -> Vec<(String, String)> {
        let b = src.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        let is_ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        let is_head = |c: u8| c.is_ascii_alphabetic() || c == b'_';
        while i < b.len() {
            if !is_head(b[i]) {
                i += 1;
                continue;
            }
            let mut parts = Vec::new();
            loop {
                let s = i;
                while i < b.len() && is_ident(b[i]) {
                    i += 1;
                }
                parts.push(src[s..i].to_string());
                if i + 1 < b.len() && b[i] == b'.' && is_head(b[i + 1]) {
                    i += 1;
                    continue;
                }
                break;
            }
            let mut k = i;
            while k < b.len() && matches!(b[k], b' ' | b'\t' | b'\n' | b'\r') {
                k += 1;
            }
            // Call position: `(` directly, or generic args `<T>(`.
            let is_call = k < b.len()
                && (b[k] == b'(' || (b[k] == b'<' && k + 1 < b.len() && is_head(b[k + 1])));
            if is_call && parts.len() >= 2 {
                let name = parts.pop().unwrap();
                out.push((parts.join("."), name));
            }
        }
        out
    }

    /// The [`super::PROGRAM_DEPS`] table must cover every pure-ZZ
    /// cross-program call: if program P calls `ns.name` and `ns.name` is
    /// defined by program Q, the closure of {P} must contain Q. Scoped
    /// `zz run` executions rely on this — update the table when stdlib
    /// sources gain cross-module helpers (this test names the missing edge).
    #[test]
    fn stdlib_program_closure_covers_cross_calls() {
        let programs = zz_stdlib_programs();
        // Fully-qualified pure-ZZ func → defining program, from OWN
        // declarations (funcs maps carry the seed — see own_func_names).
        let mut definer: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (idx, tp) in programs.iter().enumerate() {
            let tp = tp.as_ref().expect("stdlib module should compile");
            for key in super::own_func_names(tp) {
                definer.insert(key.clone(), idx);
                definer.insert(format!("std.{key}"), idx);
            }
        }
        // Own namespaces per program (for the closure request below).
        let own_ns: Vec<Vec<String>> = programs
            .iter()
            .map(|tp| {
                let tp = tp.as_ref().expect("stdlib module should compile");
                let mut v: Vec<String> = super::own_func_names(tp)
                    .iter()
                    .map(|k| k.split('.').next().unwrap_or("").to_string())
                    .collect();
                v.sort();
                v.dedup();
                v
            })
            .collect();
        let mut missing = Vec::new();
        for (idx, (src_name, src)) in ZZ_SOURCES.iter().enumerate() {
            for (ns, name) in dotted_calls(src) {
                let norm = ns.strip_prefix("std.").unwrap_or(&ns);
                let key = format!("{norm}.{name}");
                let Some(&q) = definer.get(&key) else {
                    continue;
                }; // native/unknown
                if q == idx {
                    continue;
                }
                // Value-method lookalikes (`x.len(` where x is a local):
                // conservative — still demand the edge (safe direction).
                let closure = super::stdlib_program_closure(&own_ns[idx]);
                if !closure.contains(&q) {
                    missing.push(format!(
                        "{src_name} calls {key} (program {q}): add it to PROGRAM_DEPS[{idx}]"
                    ));
                }
            }
        }
        missing.sort();
        missing.dedup();
        assert!(
            missing.is_empty(),
            "PROGRAM_DEPS misses {} edge(s):\n  {}",
            missing.len(),
            missing.join("\n  ")
        );
    }

    /// Spot-check the closure shape: requesting one leaf module pulls its
    /// runtime deps but not the world; unknown (native-only) modules pull
    /// nothing.
    #[test]
    fn stdlib_program_closure_shape() {
        let only_str = super::stdlib_program_closure(&["str".to_string()]);
        // str helpers live in str/mod.zz (0) and bytes/mod.zz (20); the
        // always-loaded bare builtins (io 23..=26, assert 27) ride along.
        assert_eq!(
            only_str,
            vec![0, 20, 23, 24, 25, 26, 27],
            "str closure, got {only_str:?}"
        );
        let none = super::stdlib_program_closure(&["sqlz".to_string()]);
        assert_eq!(
            none,
            vec![23, 24, 25, 26, 27],
            "native-only modules still need the bare builtins"
        );
        let empty = super::stdlib_program_closure(&[]);
        assert_eq!(
            empty,
            vec![23, 24, 25, 26, 27],
            "import-free programs still need the bare builtins"
        );
    }

    /// The static [`super::PROGRAM_MODULES`] table must cover every dotted
    /// namespace the sources declare, and name only real loader modules:
    /// the runtime closure never compiles, so a missing entry silently
    /// drops executable code on scoped runs (extra entries only cost time).
    /// Non-dotted declarations (impl methods like `ArgsParser.new`) ride
    /// with their file's module — reachable only through its import.
    #[test]
    fn stdlib_program_ownership_table_exact() {
        let programs = zz_stdlib_programs();
        assert_eq!(
            programs.len(),
            super::PROGRAM_MODULES.len(),
            "SLOTS/table must cover every source"
        );
        let valid: std::collections::HashSet<&str> =
            crate::STDLIB_MODULES.iter().copied().collect();
        for (idx, tp) in programs.iter().enumerate() {
            let tp = tp.as_ref().expect("stdlib module should compile");
            for key in super::own_func_names(tp) {
                if let Some((ns, _)) = key.split_once('.') {
                    assert!(
                        super::PROGRAM_MODULES[idx].contains(&ns),
                        "program {idx} declares {key} but serves {:?}",
                        super::PROGRAM_MODULES[idx]
                    );
                }
            }
            for served in super::PROGRAM_MODULES[idx] {
                assert!(
                    valid.contains(served),
                    "program {idx} serves unknown module {served}"
                );
            }
        }
    }
}
