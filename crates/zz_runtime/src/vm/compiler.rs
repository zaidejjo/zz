use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Arc;

use zz_frontend::ast::{
    BinOp, Block, Expr, FmtPart, NodeId, Param, Pattern, Program, Stmt, TyKind,
};
use zz_frontend::move_elide::{
    classify_self_assign, classify_self_concat, classify_self_insert, classify_self_prepend,
    count_refs, has_assignment_to, has_call, has_closure_or_spawn, has_early_exit,
    is_insert_callee, is_insert_method_on, unqualify_expr, MoveKind,
};
use zz_frontend::span::Span;

use super::capture::*;
use super::chunk::Chunk;
use super::op::{
    Op, TakeHome, IS_ARRAY, IS_BOOL, IS_BYTES, IS_CHAN, IS_DB, IS_DICT, IS_FLAT_ARRAY, IS_FLOAT,
    IS_FUNC, IS_HTTP_REQUEST, IS_HTTP_SERVER, IS_INT, IS_JSON, IS_NATIVE, IS_OBJECT, IS_OPAQUE,
    IS_OPTION, IS_RANGE, IS_RESPONSE, IS_RESULT, IS_STR, IS_TASK_JOIN, IS_TCP_LISTENER,
    IS_TCP_STREAM, IS_TUPLE, IS_UNIT, IS_WEAK,
};
use crate::value::{FlatKind, Value};

// Counter for [`zz_checker::lookup_std`] calls made from the VM compiler.
//
// Checked (typed) user programs carry per-node [`Resolution`]s and should
// resolve call targets from that table rather than re-deriving them via
// `lookup_std`. `lookup_std` is only legitimately used by the compiler for
// canonical-name fallback in `func_info_contains`/`func_info_get`. Tests
// assert that non-stdlib codegen performs zero such calls.
//
// `thread_local!` (rather than a process-global `static`) so that parallel
// test threads cannot observe each other's increments between `reset` and
// `assert` (cargo runs lib tests in parallel by default).
thread_local! {
    static LOOKUP_STD_CALLS: Cell<usize> = const { Cell::new(0) };
}

/// Returns the current `lookup_std` call count (for tests).
#[allow(dead_code)]
pub(crate) fn lookup_std_calls() -> usize {
    LOOKUP_STD_CALLS.with(|c| c.get())
}

/// Resets the `lookup_std` call counter (for tests).
#[allow(dead_code)]
pub(crate) fn reset_lookup_std_calls() {
    LOOKUP_STD_CALLS.with(|c| c.set(0));
}

/// Extract an integer literal from an expression, if it is one.
fn int_literal(e: &Expr) -> Option<i64> {
    match unparen(e) {
        Expr::Int { value, .. } => Some(*value),
        _ => None,
    }
}

/// Return the [`FlatKind`] for a checked `Array(Int|Float|Bool)` type,
/// else `None`. Used to decide whether an array literal/declaration can
/// lower to flat (unboxed) storage.
fn flat_array_kind(ty: &zz_checker::Type) -> Option<FlatKind> {
    use zz_checker::Type as T;
    match ty {
        T::Array(inner) => match inner.as_ref() {
            T::Int => Some(FlatKind::Int),
            T::Float => Some(FlatKind::Float),
            T::Bool => Some(FlatKind::Bool),
            _ => None,
        },
        _ => None,
    }
}

/// Non-`Int` literal as a runtime value, for the constant-pool fusion.
///
/// `Int` literals go through [`int_literal`] (inline immediate) and `None`
/// literals (`nil`/`none`) through the generic path.
fn const_literal(e: &Expr) -> Option<Value> {
    match unparen(e) {
        Expr::Str { value, .. } => Some(Value::Str(value.clone().into())),
        Expr::Float { value, .. } => Some(Value::Float(*value)),
        Expr::Bool { value, .. } => Some(Value::Bool(*value)),
        _ => None,
    }
}

/// Strip redundant `(...)` wrappers. The parser keeps them so spans stay
/// attached; fusion analyses look through them.
fn unparen(e: &Expr) -> &Expr {
    match e {
        Expr::Paren { expr, .. } => unparen(expr),
        other => other,
    }
}

/// Mirror a comparison so its operands can swap sides: `N < x` is `x > N`.
///
/// `Eq`/`Ne` are symmetric; `None` for anything that is not a comparison.
fn flip_compare(op: BinOp) -> Option<BinOp> {
    Some(match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::Gt => BinOp::Lt,
        BinOp::Le => BinOp::Ge,
        BinOp::Ge => BinOp::Le,
        BinOp::Eq => BinOp::Eq,
        BinOp::Ne => BinOp::Ne,
        _ => return None,
    })
}

/// A compile-time-resolved local variable.
struct Local {
    name: String,
    /// Stack slot index (relative to the frame base). Unused when `in_env`.
    slot: usize,
    /// Scope depth at which the local was declared.
    /// The local lives in the environment (captured by a closure, or a
    /// top-level global) instead of a stack slot.
    in_env: bool,
}

/// How a variable reference resolves.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resolved {
    /// A local stack slot.
    Slot(usize),
    /// The environment chain (global, captured-from-outer, func, or native).
    Env,
    /// A module-level `state` binding — lives in the shared state registry.
    State,
}

/// Compiled info for a known function, used to reorder named args
/// and fill defaults at call sites.
#[derive(Debug, Clone)]
struct FuncInfo {
    param_names: Vec<String>,
    has_default: Vec<bool>,
    defaults: Vec<Option<Box<Expr>>>,
}

/// Lowers an AST into a [`Chunk`].
pub struct Compiler {
    chunk: Chunk,
    /// Active locals, innermost last.
    locals: Vec<Local>,
    /// Current lexical scope depth (0 = function/top level).
    scope_depth: usize,
    /// Stack height relative to the frame base, tracked so declarations can
    /// be assigned slot indices.
    stack_height: usize,
    /// Names referenced by nested closures but not defined within them.
    /// Such names must live in the environment so closures can capture them.
    captured: std::collections::HashSet<String>,
    /// True for the top-level program chunk (depth-0 declarations are
    /// globals, stored in the environment).
    is_main: bool,
    /// Top-level names that nested closures/functions reference. These must
    /// stay in the environment (capture-by-reference); all other top-level
    /// names are promoted to frame slots.
    captured_at_top: std::collections::HashSet<String>,
    /// Slots reserved at the frame base for promoted top-level vars,
    /// in declaration order.
    promoted_slots: std::collections::HashMap<String, usize>,
    /// Known function signatures for named-arg reordering.
    func_info: std::collections::HashMap<String, FuncInfo>,
    /// Resolved type per scoped expression key, shared from the HIR.
    /// When present, the compiler can make type-driven decisions (e.g.
    /// integer-specific bytecode, direct field access).
    types: Option<Arc<HashMap<zz_checker::SpanKey, zz_checker::Type>>>,
    /// Checker per-node resolutions (calls, methods, fields, variants,
    /// coercions), present for checked typed programs. Sub-compilers share
    /// the table.
    resolutions: Option<Arc<zz_checker::Resolutions>>,
    /// Reverse map: func name → Symbol id. Used to resolve `type_scope`
    /// to a `Symbol` for [`SpanKey`] construction in typed lookups.
    symbol_map: HashMap<String, u32>,
    /// Enclosing item for typed lookups (function name, `Type.method`,
    /// or `<top>`): spans repeat across modules.
    type_scope: String,
    /// Struct definitions from the HIR, keyed by fully-qualified name.
    /// Enables type-driven field access indexing and other struct optimizations.
    structs: Option<HashMap<String, zz_checker::StructSig>>,
    /// Known native function names, for direct native call dispatch.
    native_names: Option<Arc<std::collections::HashSet<String>>>,
    /// User enum signatures, keyed by fully-qualified name. Lets the
    /// call compiler verify the trailing path component is really a
    /// variant before treating an enum-typed call as construction.
    enums: Option<HashMap<String, zz_checker::EnumSig>>,
    /// True while compiling the SQL argument of `sqlz.query`/`sqlz.exec`:
    /// the Fmt lowers to template + bound params (DbQuery) instead of
    /// string concatenation.
    in_db_query: bool,
    /// Pending take for `x = f(x, ...)`: while set, the single `x` load
    /// takes instead of cloning (see `zz_frontend::move_elide`). Consumed
    /// by the matching load; cleared after the RHS compiles either way.
    move_take: Option<(String, TakeHome)>,
    /// Qualified top-level declaration names, inherited by sub-compilers so
    /// function bodies can normalize module-global references the same way
    /// the top level does.
    top_globals: std::collections::HashSet<String>,
    /// Module-level `state` binding names. State bindings live in the
    /// shared registry, not in frame slots or the env chain.
    state_names: std::collections::HashSet<String>,
    /// Names known to hold a flat (unboxed) array at runtime: empty typed
    /// literal declarations (`arr: [int] = []`) lowered by the `Stmt::Decl`
    /// fast path. Only these are safe to read with `FlatGet`/`FlatLen`;
    /// other `Array`-typed variables are boxed at runtime.
    flat_vars: std::collections::HashSet<String>,
    /// `Type.method` names defined by an `impl` block in this compilation
    /// unit. A struct-typed receiver can then be resolved at compile time
    /// (see `resolved_method`) instead of through the dynamic call op.
    impl_methods: std::collections::HashSet<String>,
    /// Nesting depth of `atomic { }` blocks being compiled. When > 0,
    /// statements inside an atomic body already hold the state lock via
    /// `Op::Atomic`, so batch begin/end wrapping is skipped (it would
    /// prematurely release the lock).
    in_atomic_depth: u32,
    /// Nesting depth of state-batch regions being compiled. When > 0,
    /// nested state reads skip batch begin/end to avoid nested lock regions.
    in_batch_depth: u32,
    /// Set while compiling the cell (receiver + arguments) of a call whose
    /// evaluation is one pure region (R2). The matching call op closes the
    /// region before it runs; `StateBatchEnd` is emitted from `emit`.
    pending_call_region: bool,
}

enum JumpKind {
    Always,
    IfFalse,
    IfTrue,
    IfFalseBool(Span),
}

/// What a compiled statement leaves on the stack.
#[derive(Clone, Copy, PartialEq)]
enum StmtValue {
    /// A slot declaration: the value stays as the slot's storage.
    Keep,
    /// A value that should be discarded by the caller.
    Discard,
    /// Nothing on the stack.
    None,
}

/// What a compiled block body left on the stack, reported to its caller.
///
/// A live body leaves its result value (settled by the caller's
/// `SetLoopResult`/use); a dead body leaves nothing at all.
struct BodyTail {
    /// The body's final statement left slot storage that `PopN` consumed:
    /// a loop caller's `SetLoopResult` pops one more value, so it must then
    /// emit a `Unit` top-up to stay balanced.
    needs_result_unit: bool,
}

impl Default for Compiler {
    fn default() -> Self {
        Self::new()
    }
}

impl Compiler {
    pub fn new() -> Self {
        Compiler {
            chunk: Chunk::new(),
            locals: Vec::new(),
            scope_depth: 0,
            stack_height: 0,
            captured: std::collections::HashSet::new(),
            is_main: false,
            captured_at_top: std::collections::HashSet::new(),
            promoted_slots: std::collections::HashMap::new(),
            func_info: std::collections::HashMap::new(),
            types: None,
            resolutions: None,
            symbol_map: HashMap::new(),
            structs: None,
            native_names: None,
            enums: None,
            in_db_query: false,
            move_take: None,
            top_globals: std::collections::HashSet::new(),
            state_names: std::collections::HashSet::new(),
            flat_vars: std::collections::HashSet::new(),
            impl_methods: std::collections::HashSet::new(),
            in_atomic_depth: 0,
            in_batch_depth: 0,
            pending_call_region: false,
            type_scope: zz_checker::TOP_SCOPE.to_string(),
        }
    }

    /// Record every `impl` method this program defines, before anything is
    /// compiled: call sites may appear above the `impl` block (forward
    /// references), and `Stmt::Impl` bodies are compiled in source order.
    fn collect_impl_methods(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            let Stmt::Impl { name, methods, .. } = stmt else {
                continue;
            };
            let type_name = name.join(".");
            for method in methods {
                if let Stmt::Func { name: mname, .. } = method {
                    self.impl_methods
                        .insert(format!("{type_name}.{}", mname.join(".")));
                }
            }
        }
    }

    /// Compile a whole program. The top level runs in the interpreter's root
    /// scope (no `EnterScope`), matching the tree-walker.
    pub fn compile_program(program: &Program) -> Chunk {
        Self::compile_program_opt(program, None)
    }

    /// Like [`compile_program`](Self::compile_program), but the compiler
    /// knows every registered native name — so statement-level call shapes
    /// that collide with builtins (`fs.append`, `fs.remove`, …) lower as
    /// real native calls instead of array-method write-backs.
    pub fn compile_program_with_natives(
        program: &Program,
        native_names: Arc<std::collections::HashSet<String>>,
    ) -> Chunk {
        Self::compile_program_opt(program, Some(native_names))
    }

    fn compile_program_opt(
        program: &Program,
        native_names: Option<Arc<std::collections::HashSet<String>>>,
    ) -> Chunk {
        let mut c = Compiler::new();
        c.is_main = true;
        c.native_names = native_names;
        c.collect_impl_methods(&program.stmts);
        // Collect top-level declared names (post-rewrite, so namespaced).
        let mut top_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for stmt in &program.stmts {
            match stmt {
                Stmt::Decl { name, pub_, .. } => {
                    top_names.insert(name.name.clone());
                    // pub bindings are exported cross-module via the env and
                    // must never be promoted to frame-local slots.
                    if *pub_ {
                        c.captured_at_top.insert(name.name.clone());
                    }
                }
                Stmt::Func { name, .. } => {
                    top_names.insert(name.join("."));
                }
                _ => {}
            }
        }
        // Pre-scan: names referenced by nested closures/functions must stay
        // in the environment so closures can capture them by reference.
        // Everything else declared at top level can be promoted to a direct
        // frame slot, letting the slot peepholes fire in top-level loops.
        let mut defined: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut free: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Top-level statements run inline in the main frame: pass
        // `nested = false` so their references don't force environment
        // promotion (only nested function/closure bodies capture).
        for stmt in &program.stmts {
            super::capture::scan_stmt_captured(stmt, &mut defined, &mut free, false);
        }
        // Only names that are actually declared at top level matter for
        // promotion; paths like `std.time.now_ms` or `p.x` are not top-level
        // bindings and must not block promotion. For a path `ns.var.field`,
        // the captured name is the longest prefix that is a top-level decl
        // (`ns.var`), not the full path.
        let mut captured: std::collections::HashSet<String> = std::collections::HashSet::new();
        for name in &free {
            if top_names.contains(name) {
                captured.insert(name.clone());
            } else {
                // Try progressively shorter prefixes: `a.b.c` -> `a.b` -> `a`.
                let parts: Vec<&str> = name.split('.').collect();
                for end in (1..parts.len()).rev() {
                    let prefix = parts[..end].join(".");
                    if top_names.contains(&prefix) {
                        captured.insert(prefix);
                        break;
                    }
                }
            }
        }
        c.captured_at_top = captured;
        // Names referenced from nested bodies must resolve through the
        // environment wherever they are bound — including bindings that are
        // not top-level declarations: loop variables and block locals in
        // inline top-level code (`for i in 0..3 { f := |x| x + i }`). Inside
        // a function the same set comes from `scan_block_captured`; at the
        // top level the scan's `free` set *is* that set, because only nested
        // bodies contribute (`nested = false` for the inline statements).
        c.captured = free.clone();
        for stmt in &program.stmts {
            if let Stmt::Func { name, params, .. } = stmt {
                let full = name.join(".");
                c.func_info.insert(
                    full,
                    FuncInfo {
                        param_names: params.iter().map(|p| p.name.name.clone()).collect(),
                        has_default: params.iter().map(|p| p.default.is_some()).collect(),
                        defaults: params.iter().map(|p| p.default.clone()).collect(),
                    },
                );
            }
        }
        // Pre-allocate a reserved region at the frame base for every
        // promotable top-level decl, in declaration order. Statement code
        // runs above this region, so top-level slot indices are stable and
        // independent of transient stack activity (short-circuit joins etc).
        let mut promoted_index = 0usize;
        let mut promoted_slots: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for stmt in &program.stmts {
            if let Stmt::Decl { name, .. } = stmt {
                if !c.captured_at_top.contains(&name.name) {
                    promoted_slots.insert(name.name.clone(), promoted_index);
                    promoted_index += 1;
                }
            }
        }
        for _ in 0..promoted_index {
            c.emit_const(Value::Unit);
        }
        c.promoted_slots = promoted_slots;
        c.stack_height = promoted_index;
        // Qualified top-level declaration names for move-elision
        // normalization (sub-compilers inherit a clone when created).
        c.top_globals = program
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Decl { name, .. } => Some(name.name.clone()),
                _ => None,
            })
            .collect();
        // Pre-populate state_names from all `state` declarations so that
        // functions compiled later can resolve state bindings. Declarations
        // may appear after functions in source order (the loader does not
        // guarantee declaration-before-use ordering), so we collect them
        // up front (mirrors the type checker's Pass 2 reordering).
        for stmt in &program.stmts {
            if let Stmt::Decl { name, is_state, .. } = stmt {
                if *is_state {
                    c.state_names.insert(name.name.clone());
                }
            }
        }
        for (i, stmt) in program.stmts.iter().enumerate() {
            // Every statement but the last is discarded by the `Op::Pop`
            // below, so tell the compiler its value is already dead.
            let v = c.compile_stmt(stmt, i < program.stmts.len() - 1);
            if i < program.stmts.len() - 1 && matches!(v, StmtValue::Discard) {
                c.emit(Op::Pop);
            }
        }
        if program.stmts.is_empty() {
            c.emit_const(Value::Unit);
        }
        c.chunk
    }

    /// Compile a lone default-argument expression into a chunk for `.zzc`
    /// lowering (which carries no AST). The fresh compiler has no locals,
    /// so every name resolves through the environment — exactly where the
    /// AST path (`interp.eval` in the caller's environment) resolves them.
    /// The chunk leaves its value on the stack and takes no parameters.
    pub fn compile_default_expr(expr: &zz_frontend::ast::Expr) -> Chunk {
        let mut sub = Compiler::new();
        sub.captured = super::capture::scan_closure_captured(expr, &[]);
        sub.compile_expr(expr);
        sub.chunk
    }

    /// Compile a whole program with type information from the HIR.
    ///
    /// Behaves identically to [`compile_program`] but threads the resolved
    /// type map and struct definitions from the HIR into the compiler and all
    /// sub-compilers (functions, closures). The type map enables type-driven
    /// optimizations in future phases.
    pub fn compile_program_typed(
        program: &Program,
        types: Arc<HashMap<zz_checker::SpanKey, zz_checker::Type>>,
        symbol_map: HashMap<String, u32>,
        structs: HashMap<String, zz_checker::StructSig>,
        enums: HashMap<String, zz_checker::EnumSig>,
        native_names: Arc<std::collections::HashSet<String>>,
    ) -> Chunk {
        Self::compile_program_typed_with_resolutions(
            program,
            types,
            symbol_map,
            structs,
            enums,
            native_names,
            Arc::new(zz_checker::Resolutions::new()),
        )
    }

    /// Like [`compile_program_typed`](Self::compile_program_typed), but with
    /// the checker's per-node resolution table so the compiler can consume
    /// resolved call/method/field/variant targets instead of re-deriving them.
    pub fn compile_program_typed_with_resolutions(
        program: &Program,
        types: Arc<HashMap<zz_checker::SpanKey, zz_checker::Type>>,
        symbol_map: HashMap<String, u32>,
        structs: HashMap<String, zz_checker::StructSig>,
        enums: HashMap<String, zz_checker::EnumSig>,
        native_names: Arc<std::collections::HashSet<String>>,
        resolutions: Arc<zz_checker::Resolutions>,
    ) -> Chunk {
        let mut c = Compiler::new();
        c.is_main = true;
        c.types = Some(types);
        c.resolutions = Some(resolutions);
        c.symbol_map = symbol_map;
        c.structs = Some(structs);
        c.enums = Some(enums);
        c.native_names = Some(native_names);
        c.collect_impl_methods(&program.stmts);
        // Collect top-level declared names (post-rewrite, so namespaced).
        let mut top_names: std::collections::HashSet<String> = std::collections::HashSet::new();
        for stmt in &program.stmts {
            match stmt {
                Stmt::Decl { name, pub_, .. } => {
                    top_names.insert(name.name.clone());
                    if *pub_ {
                        c.captured_at_top.insert(name.name.clone());
                    }
                }
                Stmt::Func { name, .. } => {
                    top_names.insert(name.join("."));
                }
                _ => {}
            }
        }
        // Pre-scan: names referenced by nested closures/functions must stay
        // in the environment so closures can capture them by reference.
        let mut defined: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut free: std::collections::HashSet<String> = std::collections::HashSet::new();
        // Top-level statements run inline in the main frame: pass
        // `nested = false` so their references don't force environment
        // promotion (only nested function/closure bodies capture).
        for stmt in &program.stmts {
            super::capture::scan_stmt_captured(stmt, &mut defined, &mut free, false);
        }
        let mut captured: std::collections::HashSet<String> = std::collections::HashSet::new();
        for name in &free {
            if top_names.contains(name) {
                captured.insert(name.clone());
            } else {
                let parts: Vec<&str> = name.split('.').collect();
                for end in (1..parts.len()).rev() {
                    let prefix = parts[..end].join(".");
                    if top_names.contains(&prefix) {
                        captured.insert(prefix);
                        break;
                    }
                }
            }
        }
        c.captured_at_top = captured;
        // Names referenced from nested bodies must resolve through the
        // environment wherever they are bound — including bindings that are
        // not top-level declarations: loop variables and block locals in
        // inline top-level code (`for i in 0..3 { f := |x| x + i }`). Inside
        // a function the same set comes from `scan_block_captured`; at the
        // top level the scan's `free` set *is* that set, because only nested
        // bodies contribute (`nested = false` for the inline statements).
        c.captured = free.clone();
        for stmt in &program.stmts {
            if let Stmt::Func { name, params, .. } = stmt {
                let full = name.join(".");
                c.func_info.insert(
                    full,
                    FuncInfo {
                        param_names: params.iter().map(|p| p.name.name.clone()).collect(),
                        has_default: params.iter().map(|p| p.default.is_some()).collect(),
                        defaults: params.iter().map(|p| p.default.clone()).collect(),
                    },
                );
            }
        }
        let mut promoted_index = 0usize;
        let mut promoted_slots: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for stmt in &program.stmts {
            if let Stmt::Decl { name, .. } = stmt {
                if !c.captured_at_top.contains(&name.name) {
                    promoted_slots.insert(name.name.clone(), promoted_index);
                    promoted_index += 1;
                }
            }
        }
        for _ in 0..promoted_index {
            c.emit_const(Value::Unit);
        }
        c.promoted_slots = promoted_slots;
        c.stack_height = promoted_index;
        // Qualified top-level declaration names for move-elision
        // normalization (sub-compilers inherit a clone when created).
        c.top_globals = program
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Decl { name, .. } => Some(name.name.clone()),
                _ => None,
            })
            .collect();
        // Pre-populate state_names from all `state` declarations so that
        // functions compiled later can resolve state bindings. Declarations
        // may appear after functions in source order (the loader does not
        // guarantee declaration-before-use ordering), so we collect them
        // up front (mirrors the type checker's Pass 2 reordering).
        for stmt in &program.stmts {
            if let Stmt::Decl { name, is_state, .. } = stmt {
                if *is_state {
                    c.state_names.insert(name.name.clone());
                }
            }
        }
        for (i, stmt) in program.stmts.iter().enumerate() {
            // Every statement but the last is discarded by the `Op::Pop`
            // below, so tell the compiler its value is already dead.
            let v = c.compile_stmt(stmt, i < program.stmts.len() - 1);
            if i < program.stmts.len() - 1 && matches!(v, StmtValue::Discard) {
                c.emit(Op::Pop);
            }
        }
        // Top-level chunk value is the program result (`run_entry_main`
        // prints it when non-unit). Promoted slot cells live on the value
        // stack, so a trailing declaration's stored value would otherwise
        // surface as the result (e.g. `x := 41` printing `41`) — a VM-only
        // echo the native backend never had (#407). Typed top-level
        // programs always yield Unit (the 0.2.2 `zz run` contract, both
        // engines); the untyped twin keeps last-value semantics for
        // REPL-style eval (pinned by eval/tests.rs).
        c.emit_const(Value::Unit);
        // Mark scalar chunks: all params Int/Float and no non-scalar ops.
        c.chunk.is_scalar = c.is_scalar_chunk();
        // Inline zero-argument CallPath calls to small known functions.
        // Replaces `CallPath { parts: ["ns", "f"], argc: 0, ... }` with the
        // callee's body ops when the callee is ≤ 5 ops and has no `Return`.
        c.inline_zero_arg_calls();
        c.chunk
    }

    /// Post-processing pass: inline zero-argument calls to known small
    /// functions. Scans the chunk for `MakeFunc` definitions, then replaces
    /// `CallPath { parts: [...], argc: 0, ... }` ops with the callee's body.
    /// Only inlines when the callee body is ≤ 5 ops and contains no `Return`.
    /// Because splicing changes the chunk length, absolute jump targets after
    /// the splice point are shifted via [`patch_jump_targets`] so control
    /// flow still lands on the right op. Behavior-preserving: if the callee
    /// is too complex, the `CallPath` is left untouched.
    fn inline_zero_arg_calls(&mut self) {
        // Collect MakeFunc definitions: name → chunk.
        let mut funcs: std::collections::HashMap<String, &Arc<Chunk>> =
            std::collections::HashMap::new();
        for op in &self.chunk.code {
            if let Op::MakeFunc { name, chunk, .. } = op {
                funcs.insert(name.clone(), chunk);
            }
        }
        if funcs.is_empty() {
            return;
        }
        // Find CallPath ops with argc == 0 that target a known small function.
        let mut inline_sites: Vec<(usize, String, Arc<Chunk>)> = Vec::new();
        for (i, op) in self.chunk.code.iter().enumerate() {
            if let Op::CallPath { parts, argc, .. } = op {
                if *argc == 0 {
                    let name = parts.join(".");
                    if let Some(chunk) = funcs.get(&name) {
                        if chunk.code.len() <= 5
                            && !chunk.code.iter().any(|o| matches!(o, Op::Return))
                        {
                            inline_sites.push((i, name, Arc::clone(chunk)));
                        }
                    }
                }
            }
        }
        // Apply inlining from last to first to preserve indices.
        for (i, _, chunk) in inline_sites.into_iter().rev() {
            let body = chunk.code.clone();
            // The callee's body may reference slots that don't exist in the
            // caller. Since zero-arg functions have no params, their body
            // only uses slots 0..chunk.params.len() which are the callee's
            // own params (none for zero-arg). Any slot references would be
            // to the callee's own locals, which don't exist in the caller.
            // Only inline if the body uses no slots (pure constant ops).
            if body
                .iter()
                .any(|o| matches!(o, Op::LoadSlot(_) | Op::StoreSlot(_) | Op::TakeSlot(_)))
            {
                continue;
            }
            // Replace CallPath with the body's ops (minus the trailing Unit
            // if the body ends with PushConst(Unit), which is the implicit
            // return of a zero-arg function).
            //
            // Each chunk owns its own constant pool, so a callee's
            // `PushConst(i)` indexes `chunk.constants[i]`. Re-intern every
            // pushed constant into the caller's pool so indices resolve to
            // the same value across the splice.
            let body_ops: Vec<Op> = body
                .into_iter()
                .map(|op| {
                    if let Op::PushConst(i) = op {
                        let value = chunk.constants[i as usize].clone();
                        Op::PushConst(self.push_const(value))
                    } else {
                        op
                    }
                })
                .collect();
            // We replaced exactly one op (the `CallPath`), so `net` is the
            // change in chunk length. Every absolute jump/branch target
            // sitting after the splice point must shift by `net`, or it will
            // land on the wrong op after the splice.
            let net = body_ops.len() as isize - 1;
            self.chunk.code.splice(i..i + 1, body_ops);
            if net != 0 {
                Self::patch_jump_targets(&mut self.chunk.code, i, net);
            }
        }
    }

    /// Shift every absolute jump/branch target sitting after `splice_index`
    /// by `net` ops, so targets still land on the same instruction after a
    /// `splice(i..i+1, replacement)` changed the chunk length at `i`.
    /// Targets at or before `splice_index` are unaffected (a target equal to
    /// `i` now lands on the first replacement op, which is correct).
    fn patch_jump_targets(code: &mut [Op], splice_index: usize, net: isize) {
        if net == 0 {
            return;
        }
        for op in code.iter_mut() {
            match op {
                Op::Jump(t) => {
                    if *t > splice_index {
                        *t = ((*t as isize) + net) as usize;
                    }
                }
                Op::JumpIfFalse(t) => {
                    if *t > splice_index {
                        *t = ((*t as isize) + net) as usize;
                    }
                }
                Op::JumpIfTrue(t) => {
                    if *t > splice_index {
                        *t = ((*t as isize) + net) as usize;
                    }
                }
                Op::JumpIfFalseBool(t, _) => {
                    if *t > splice_index {
                        *t = ((*t as isize) + net) as usize;
                    }
                }
                Op::JumpIfFalseSlotCmpIntImm { target, .. } => {
                    if *target > splice_index {
                        *target = ((*target as isize) + net) as usize;
                    }
                }
                Op::JumpIfFalseSlotCmpIntSlot { target, .. } => {
                    if *target > splice_index {
                        *target = ((*target as isize) + net) as usize;
                    }
                }
                Op::ForSetup { exit, header, .. } => {
                    if *exit > splice_index {
                        *exit = ((*exit as isize) + net) as usize;
                    }
                    if *header > splice_index {
                        *header = ((*header as isize) + net) as usize;
                    }
                }
                Op::ForNext { exit, body, .. } => {
                    if *exit > splice_index {
                        *exit = ((*exit as isize) + net) as usize;
                    }
                    if *body > splice_index {
                        *body = ((*body as isize) + net) as usize;
                    }
                }
                Op::WhileSetup { exit, header, .. } => {
                    if *exit > splice_index {
                        *exit = ((*exit as isize) + net) as usize;
                    }
                    if *header > splice_index {
                        *header = ((*header as isize) + net) as usize;
                    }
                }
                Op::WhileCond { exit, .. } if *exit > splice_index => {
                    *exit = ((*exit as isize) + net) as usize;
                }
                _ => {}
            }
        }
    }

    /// Heuristic: `true` when every op in the chunk is scalar-safe
    /// (integer/float arithmetic, comparisons, jumps, slot ops, returns).
    /// Non-scalar ops (closures, arrays, dicts, structs, calls to non-native
    /// functions) make the chunk non-scalar. Behavior-neutral: the VM
    /// ignores this flag; AOT backends use it to skip `Value` boxing.
    fn is_scalar_chunk(&self) -> bool {
        for op in &self.chunk.code {
            match op {
                // Scalar-safe: arithmetic, comparisons, jumps, slot ops,
                // returns, control flow.
                Op::PushConst(_)
                | Op::Pop
                | Op::Swap
                | Op::Truthy
                | Op::LoadSlot(_)
                | Op::StoreSlot(_)
                | Op::TakeSlot(_)
                | Op::IntAdd(_)
                | Op::IntSub(_)
                | Op::IntMul(_)
                | Op::IntDiv(_)
                | Op::IntRem(_)
                | Op::IntNeg(_)
                | Op::IntLt(_)
                | Op::IntGt(_)
                | Op::IntLe(_)
                | Op::IntGe(_)
                | Op::IntEq(_)
                | Op::IntNe(_)
                | Op::Jump(_)
                | Op::JumpIfFalse(_)
                | Op::JumpIfTrue(_)
                | Op::JumpIfFalseBool(_, _)
                | Op::Return
                | Op::Break(_)
                | Op::Continue(_)
                | Op::SetLoopResult
                | Op::Safepoint
                | Op::SlotAddInt { .. }
                | Op::SlotInc { .. }
                | Op::SlotAddIntImm { .. }
                | Op::SlotSubIntImm { .. }
                | Op::SlotMulIntImm { .. }
                | Op::SlotBinaryInt { .. }
                | Op::SlotBinaryIntImm { .. }
                | Op::SlotLessIntSlot { .. }
                | Op::SlotLessIntImm { .. }
                | Op::SlotCmpIntSlot { .. }
                | Op::SlotCmpIntImm { .. }
                | Op::SlotCmpConst { .. }
                | Op::PushSlotIntImm { .. }
                | Op::JumpIfFalseSlotCmpIntImm { .. }
                | Op::JumpIfFalseSlotCmpIntSlot { .. }
                | Op::EnterScope
                | Op::ExitScope
                | Op::PopN { .. }
                | Op::DeferRecord => {}
                // Non-scalar: anything that creates or manipulates
                // boxed values, calls unknown functions, etc.
                _ => return false,
            }
        }
        true
    }

    fn emit(&mut self, op: Op) {
        let span = match &op {
            Op::Break(span) | Op::Continue(span) => *span,
            Op::IntAdd(span)
            | Op::IntSub(span)
            | Op::IntMul(span)
            | Op::IntDiv(span)
            | Op::IntRem(span)
            | Op::IntNeg(span)
            | Op::IntLt(span)
            | Op::IntGt(span)
            | Op::IntLe(span)
            | Op::IntGe(span)
            | Op::IntEq(span)
            | Op::IntNe(span)
            | Op::BinOp(_, span)
            | Op::UnOp(_, span) => *span,
            Op::LoadVar(_, span) | Op::StoreVar(_, span) => *span,
            Op::PushSlotIntImm { span, .. } => *span,
            Op::JumpIfFalseSlotCmpIntImm { span, .. }
            | Op::JumpIfFalseSlotCmpIntSlot { span, .. } => *span,
            Op::TakeVar(_, span)
            | Op::VecPush { span, .. }
            | Op::VecPushField { span, .. }
            | Op::VecPushMethod { span, .. }
            | Op::SetFieldTake { span, .. }
            | Op::SetFieldIndexTake { span, .. }
            | Op::StoreIndexTake { span, .. }
            | Op::CompoundIndexTake { span, .. }
            | Op::FieldBinopTake { span, .. }
            | Op::GetFieldIndex { span, .. }
            | Op::LenField { span, .. } => *span,
            Op::LoadPath(_, span) | Op::StorePath(_, span) => *span,
            Op::JumpIfFalseBool(_, span) => *span,
            Op::ForSetup { span, .. } | Op::WhileCond { span, .. } => *span,
            Op::ArrayPush(span)
            | Op::ArrayInsert(span)
            | Op::IndexOp(span)
            | Op::StoreIndexOp(span) => *span,
            Op::SliceOp(span) | Op::MakeRange(span) => *span,
            Op::MakeStruct { span, .. }
            | Op::GetField(_, span)
            | Op::SetField(_, span)
            | Op::GetFieldIdx(_, span)
            | Op::SetFieldIdx(_, span) => *span,
            Op::MakeVariant { span, .. } | Op::MatchError(span) => *span,
            Op::SpawnClosure { span, .. } => *span,
            Op::TryOp(span) | Op::Elvis(span) => *span,
            Op::Call { span, .. }
            | Op::CallPath { span, .. }
            | Op::CallMethod { span, .. }
            | Op::CallNative { span, .. } => *span,
            Op::FormatValue(span) => *span,
            Op::DbQuery { span, .. } => *span,
            _ => Span::default(),
        };
        let effect = Self::stack_effect(&op);
        // R2/R5: a call executes outside the pure region that evaluated its
        // cell. Close that region immediately before the call op runs, so the
        // call (user code, I/O, blocking) never holds the state lock.
        if self.pending_call_region && Self::is_call_op(&op) {
            self.pending_call_region = false;
            self.in_batch_depth = self.in_batch_depth.saturating_sub(1);
            self.chunk.spans.push(span);
            self.chunk.code.push(Op::StateBatchEnd(span));
        }
        self.stack_height = self.stack_height.saturating_add_signed(effect as isize);

        self.chunk.spans.push(span);
        self.chunk.code.push(op);
    }

    /// Ops that execute arbitrary code: they must not run while a state
    /// batch region holds the lock (R2).
    fn is_call_op(op: &Op) -> bool {
        matches!(
            op,
            Op::Call { .. }
                | Op::CallPath { .. }
                | Op::CallMethod { .. }
                | Op::CallNative { .. }
                | Op::SpawnClosure { .. }
                | Op::DbQuery { .. }
        )
    }

    /// Net stack effect of an instruction (values pushed minus popped).
    fn stack_effect(op: &Op) -> i64 {
        match op {
            Op::PushConst(_) => 1,
            Op::Pop => -1,
            Op::Rot3 => 0,
            Op::Swap => 0,
            Op::Truthy => 0,
            Op::IsType { .. } => 0,
            Op::LoadVar(..) | Op::LoadPath(..) | Op::LoadSlot(_) => 1,
            Op::TakeSlot(_) | Op::TakeVar(..) => 1,
            Op::DefineVar(_) => 0,
            Op::StoreVar(..) | Op::StorePath(..) | Op::StorePathTake { .. } | Op::StoreSlot(_) => {
                -1
            }
            Op::VecPush { .. }
            | Op::VecInsert { .. }
            | Op::VecPushField { .. }
            | Op::VecPushMethod { .. } => -1,
            Op::SetFieldTake { .. } | Op::FieldBinopTake { .. } => -1,
            Op::SetFieldIndexTake { .. } => -2,
            Op::StoreIndexTake { .. } => -2,
            Op::StrConcatTake { .. } => -1,
            Op::StrPrependTake { .. } => -1,
            Op::CompoundIndexTake { .. } => -2,
            Op::GetFieldIndex { .. } => 0,
            Op::GetFieldSlotIdx { .. } => 0,
            Op::LenField { .. } => 1,
            Op::SlotAddInt { .. } => 0,
            Op::SlotInc { .. } => 0,
            Op::SlotAddIntImm { .. } => 0,
            Op::SlotSubIntImm { .. } => 0,
            Op::SlotMulIntImm { .. } => 0,
            Op::SlotLessIntSlot { .. }
            | Op::SlotLessIntImm { .. }
            | Op::SlotCmpIntSlot { .. }
            | Op::SlotCmpIntImm { .. }
            | Op::SlotCmpConst { .. }
            | Op::PushSlotIntImm { .. } => 1,
            // The fused conditional jumps read slots and branch: net 0, the
            // same as the compare (+1) plus `jfb` (-1) they replace.
            Op::JumpIfFalseSlotCmpIntImm { .. } | Op::JumpIfFalseSlotCmpIntSlot { .. } => 0,
            Op::SlotBinaryInt { .. } | Op::SlotBinaryIntImm { .. } => 0,
            Op::MakeFunc { .. }
            | Op::RegisterStruct { .. }
            | Op::RegisterEnum { .. }
            | Op::MakeClosure { .. } => 1,
            Op::SpawnClosure { .. } => 1,
            Op::IntAdd(..)
            | Op::IntSub(..)
            | Op::IntMul(..)
            | Op::IntDiv(..)
            | Op::IntRem(..)
            | Op::IntLt(..)
            | Op::IntGt(..)
            | Op::IntLe(..)
            | Op::IntGe(..)
            | Op::IntEq(..)
            | Op::IntNe(..) => -1,
            Op::IntNeg(..) => 0,
            Op::BinOp(..) => -1,
            Op::UnOp(..) => 0,
            Op::Jump(_) => 0,
            Op::JumpIfFalse(_) | Op::JumpIfTrue(_) | Op::JumpIfFalseBool(..) => -1,
            Op::Return => -1,
            Op::ForSetup { num_vars, .. } => 1 + *num_vars as i64,
            Op::ForNext { .. } => 0,
            Op::WhileSetup { .. } => 0,
            Op::WhileCond { .. } => -1,
            Op::Break(_) | Op::Continue(_) => 0,
            Op::SetLoopResult => -1,
            Op::Safepoint => 0,
            Op::MakeArray(n) => 1 - *n as i64,
            // Pops the length (`Int`), pushes the flat array: net 0.
            Op::MakeFlatArray { .. } => 0,
            Op::UnpackTuple(n) => *n as i64 - 1,
            Op::ArrayPush(_) => -1,
            Op::ArrayInsert(_) => -2,
            Op::MakeDict(n) => 1 - 2 * *n as i64,
            Op::IndexOp(_) => -1,
            Op::IndexIntSlot { .. } => 0,
            Op::IndexDictInt { .. } => 0,
            // FlatGet/FlatLen read from slots and push onto the stack: +1.
            // FlatSet reads all three operands from slots: net 0.
            Op::FlatGet { .. } => 1,
            Op::FlatSet { .. } => 0,
            Op::FlatLen { .. } => 1,
            Op::StoreIndexOp(_) => -2,
            Op::CompoundIndexOp { .. } => -2,
            Op::SliceOp(_) => -2,
            Op::MakeRange(_) => -1,
            Op::MakeStruct { field_names, .. } => 1 - field_names.len() as i64,
            Op::MakeEnum { argc, .. } => 1 - (*argc as i64),
            Op::GetField(..) | Op::GetFieldIdx(..) => 0,
            Op::SetField(..) | Op::SetFieldIdx(..) => -1,
            Op::CompoundFieldOp { .. } => -1,
            Op::MakeVariant { has_arg, .. } => {
                if *has_arg {
                    0
                } else {
                    1
                }
            }
            Op::MatchArm { .. } => -1,
            Op::MatchGuard { .. } => -1,
            Op::MatchError(_) => 0,
            Op::IfLetMatch { .. } => -1,
            Op::TryOp(_) => 0,
            Op::Elvis(_) => 1,
            Op::ElvisResult => -2,
            Op::Call { argc, .. } | Op::CallMethod { argc, .. } => -(*argc as i64),
            Op::CallNative { argc, .. } => 1 - (*argc as i64),
            Op::CallPath { argc, .. } => 1 - (*argc as i64),
            Op::Concat(n) => 1 - *n as i64,
            Op::FormatValue(_) => -1,
            // DbQuery pops nparams bound values + template, pushes
            // template + params back: net 0 (reordering only).
            Op::DbQuery { .. } => 0,
            Op::EnterScope | Op::ExitScope => 0,
            Op::PopN { n, .. } => -(*n as i64),
            Op::DeferRecord => -1,
            // Shared mutable state (D1/D2/D3/D9).
            Op::LoadState(..) => 1,
            Op::StoreState(..) => -1,
            Op::RmwState(..) => 0,
            // The atomic body runs as a frame; its implicit chunk-end return
            // pushes one value onto the caller's stack (which the owning
            // statement pops). Counting it as 0 shifted every later local
            // slot one too low — `x := 1; atomic {…}; y := p.x` made `y`
            // alias `x`'s slot.
            Op::Atomic { .. } => 1,
            Op::StateBatchBegin(..) => 0,
            Op::StateBatchEnd(..) => 0,
        }
    }

    fn declare_local(&mut self, name: &str) -> bool {
        // Top-level names referenced by nested closures/functions must stay
        // in the environment (capture-by-reference). All other names resolve
        // to frame slots. Top-level (is_main && depth 0) declarations are
        // handled directly in `compile_stmt` (reserved-slot promotion); this
        // method handles function-local and nested-scope declarations.
        if self.captured.contains(name) {
            self.emit(Op::DefineVar(name.to_string()));
            self.locals.push(Local {
                name: name.to_string(),
                slot: 0,
                in_env: true,
            });
            false
        } else {
            let slot = self.stack_height - 1;
            self.locals.push(Local {
                name: name.to_string(),
                slot,
                in_env: false,
            });
            true
        }
    }

    fn resolve(&self, name: &str) -> Resolved {
        // State bindings live in the shared registry, not in slots or env.
        if self.state_names.contains(name) {
            return Resolved::State;
        }
        for local in self.locals.iter().rev() {
            if local.name == name {
                return if local.in_env {
                    Resolved::Env
                } else {
                    Resolved::Slot(local.slot)
                };
            }
        }
        Resolved::Env
    }

    /// Look up the resolved type for an expression by its scoped key.
    /// Returns `None` when type info is unavailable (no HIR, or expression
    /// was not resolved by the checker).
    fn type_of(&self, span: Span) -> Option<&zz_checker::Type> {
        let sym_id = self.symbol_map.get(&self.type_scope)?;
        self.types
            .as_ref()
            .and_then(|t| t.get(&zz_checker::SpanKey::new(zz_arena::Symbol(*sym_id), span)))
    }

    /// Checker resolution recorded for `node_id`, if this compile was given a
    /// resolution table.
    fn resolution(&self, node_id: NodeId) -> Option<&zz_checker::Resolution> {
        self.resolutions.as_ref().and_then(|r| r.get(&node_id))
    }

    /// Variant methods with a canonical `<ns>.<method>` native *and* an
    /// AOT C twin (`option.*` / `result.*`, see `zz_stdlib` and
    /// `zz_codegen::lower::native_impl`). Restricting static resolution to
    /// this family keeps the emitter close to the runtime's method table.
    const VARIANT_METHODS: &'static [&'static str] = &["unwrap", "unwrap_or", "expect"];

    /// Method namespace of a variant receiver, or `None` for every other
    /// type (including unresolved inference variables).
    fn variant_ns(ty: &zz_checker::Type) -> Option<&'static str> {
        match ty {
            zz_checker::Type::Option(_) => Some("option"),
            zz_checker::Type::Result(_, _) => Some("result"),
            _ => None,
        }
    }

    /// Resolve `<ns>.<method>` for a variant method call statically, or
    /// `None` to keep the dynamic `CallMethod`.
    ///
    /// The VM's `CallMethod` dispatch is receiver-value driven: struct
    /// field, then a bare free function, then the receiver's method
    /// namespace. A variant has no fields, and this bails whenever a
    /// same-named function exists, so the namespace step is exactly what
    /// the call would take at run time. Emitting it as `CallNative` is
    /// behaviour-identical for the VM and makes the call visible to the
    /// AOT backends, which have no run-time method table (#508).
    fn variant_method_native(&self, ns: &str, method: &str) -> Option<String> {
        if !Self::VARIANT_METHODS.contains(&method) {
            return None;
        }
        // `lookup_method_recv` tries a bare free function before the
        // namespace; keep the dynamic path whenever one could exist.
        let suffix = format!(".{method}");
        if self
            .func_info
            .keys()
            .any(|k| k == method || k.ends_with(&suffix))
        {
            return None;
        }
        let dotted = format!("{ns}.{method}");
        self.native_names
            .as_ref()
            .filter(|natives| natives.contains(&dotted))
            .map(|_| dotted)
    }

    /// Statically resolved `Type.method` target for a method call, or `None`
    /// to keep the dynamic op.
    ///
    /// `lookup_method_recv`'s order is: a field of that name, then a field
    /// promoted from an embedded struct, then `Type.method`. A plain struct
    /// receiver with neither of the first two — the struct has no field of
    /// that name and no embedded-shaped field at all — plus an `impl`
    /// compiled in this unit can therefore only reach `Type.method`. The call
    /// then compiles as the path call `Type.method(recv, ...)`, which
    /// `Op::CallPath` enters through `try_enter_direct_call`: no
    /// `"Type.method"` key allocation, no `Value::Func` boxing, no generic
    /// dispatch.
    ///
    /// Deliberately conservative — a wrong answer would change which function
    /// runs — so it bails on anything it cannot prove: non-struct types,
    /// unknown structs (cross-module), any embedded-shaped field, and any
    /// `impl` that was not compiled in this unit.
    fn resolved_method(
        &self,
        ty: Option<&zz_checker::Type>,
        method: &str,
    ) -> Option<(String, String)> {
        let structs = self.structs.as_ref()?;
        // A struct instance type is `Struct(name, args)`; the name is the
        // same one `Op::MakeStruct`/`RegisterStruct` and `impl` blocks use.
        let zz_checker::Type::Struct(type_name, _) = ty? else {
            return None;
        };
        let sig = structs.get(type_name.as_str())?;
        let shadowed = sig.fields.iter().any(|(fname, fty)| {
            fname.as_str() == method
                || match fty {
                    // Runtime promotion (`is_embedded_value`) promotes a
                    // field whose value's type name ends in the field name;
                    // this is the static twin. Present at all = bail.
                    zz_checker::Type::Struct(n, _) => {
                        n.rsplit('.').next().unwrap_or(n.as_str()) == fname
                    }
                    _ => false,
                }
        });
        if shadowed {
            return None;
        }
        let joined = format!("{type_name}.{method}");
        if !self.impl_methods.contains(&joined) {
            return None;
        }
        Some((type_name.clone(), joined))
    }

    /// Receiver's checker type, preferring the slot table for named
    /// bindings (recorded for every binding, independent of span coverage)
    /// and falling back to the span map for compound receivers such as
    /// `.some(1).unwrap_or(0)`.
    fn receiver_type(&self, recv: &Expr) -> Option<&zz_checker::Type> {
        if let Expr::Ident { name, .. } = recv {
            if let Resolved::Slot(slot) = self.resolve(name) {
                if let Some(Some(ty)) = self.chunk.slot_types.get(slot) {
                    return Some(ty);
                }
            }
        }
        self.type_of(recv.span())
    }

    /// Record a named slot's declared type (see `Chunk::slot_types`).
    /// No-ops without type info; joins on reuse (conflicts widen to the
    /// `Error` top), so every entry over-approximates all values its slot
    /// ever holds. Only named bindings call this — temps, desugar
    /// interiors, and env-captured bindings never do.
    fn record_slot(&mut self, slot: usize, ty: Option<zz_checker::Type>) {
        let Some(ty) = ty else { return };
        // Inference leftovers and the bottom type carry no usable layout:
        // skip rather than record (absence = Unknown = boxed downstream).
        // Skipping only ever loses precision, never soundness.
        if matches!(ty, zz_checker::Type::Var(_) | zz_checker::Type::Never) {
            return;
        }
        if self.chunk.slot_types.len() <= slot {
            self.chunk.slot_types.resize(slot + 1, None);
        }
        let entry = &mut self.chunk.slot_types[slot];
        *entry = Some(match entry.take() {
            None => ty,
            Some(prev) => Self::join_recorded(prev, ty),
        });
    }

    /// Element types for a `for` loop's variables from the iterable's
    /// resolved type. `None` means "leave Unknown" (dynamic iterables,
    /// non-iterables, exotic arities — all soundly boxed downstream).
    fn iter_elems(ty: &zz_checker::Type, nvars: usize) -> Option<Vec<zz_checker::Type>> {
        use zz_checker::Type as T;
        match ty {
            T::Array(t) => Some(vec![(**t).clone(); nvars]),
            T::Range(_) => {
                if nvars <= 1 {
                    Some(vec![T::Int; nvars])
                } else {
                    None
                }
            }
            T::Dict(k, v) => match nvars {
                1 => Some(vec![(**k).clone()]),
                2 => Some(vec![(**k).clone(), (**v).clone()]),
                _ => None,
            },
            // Bytes iterate ints; multi-var bytes loops are rejected by
            // the checker, but recording Ints here stays sound anyway
            // (unreachable on valid code).
            T::Bytes => Some(vec![T::Int; nvars]),
            _ => None,
        }
    }

    /// Join two recorded slot types: identical stays, ANY conflict widens to
    /// [`zz_checker::Type::Error`] — the record lattice's top ("statically
    /// unknown, suppress cascading errors"). A slot reused across disjoint
    /// lifetimes with different types (e.g. sequential `for i` / `for name`
    /// loops sharing one frame slot) is genuinely polymorphic: no single
    /// exact type describes it, and a `Union` entry would poison every load
    /// into downstream member-typed stores (`found = i` would
    /// false-reject). `Error` lowers to `IrType::Error`, which the verifier
    /// wildcard-accepts and no backend ever unboxes — so all it ever costs
    /// is boxing, which an unboxer couldn't avoid there anyway. Absorbing:
    /// any later join with `Error` stays `Error`.
    fn join_recorded(a: zz_checker::Type, b: zz_checker::Type) -> zz_checker::Type {
        if a == b {
            a
        } else {
            zz_checker::Type::Error
        }
    }

    /// Match `x = x + y` / `x = y + x` where `x` and `y` both resolve to
    /// local slots. Returns `(dst, src)` so the VM can fuse the load/add/
    /// store into a single in-place `SlotAddInt`.
    fn try_slot_add(&self, target: &str, value: &Expr) -> Option<(u16, u16)> {
        let Expr::Binary {
            op: binop,
            left,
            right,
            ..
        } = value
        else {
            return None;
        };
        if *binop != zz_frontend::ast::BinOp::Add {
            return None;
        }
        // NOTE: no static type guard here. The VM's `SlotAddInt` already has a
        // safe slow path (`eval_binary`) for non-Int operands, so emitting the
        // fused op for any slot-resolvable operands is correct — it just pays
        // one extra tag check on the slow path when the static type is unknown
        // or non-Int. This lets fusion fire even when the checker didn't
        // annotate a given span (the common case for loop-carried locals).
        let dst = match self.resolve(target) {
            Resolved::Slot(slot) => slot as u16,
            Resolved::Env | Resolved::State => return None,
        };
        let src = match (left.as_ref(), right.as_ref()) {
            (Expr::Ident { name: ln, .. }, Expr::Ident { name: rn, .. }) => {
                // `x = x + y` -> dst + src, or `x = y + x` -> dst + src
                if ln == target {
                    match self.resolve(rn) {
                        Resolved::Slot(slot) => slot as u16,
                        Resolved::Env | Resolved::State => return None,
                    }
                } else if rn == target {
                    match self.resolve(ln) {
                        Resolved::Slot(slot) => slot as u16,
                        Resolved::Env | Resolved::State => return None,
                    }
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        Some((dst, src))
    }

    // ---- move-on-self-reassign (append elision) ----
    //
    // `x = vec.push(x, e)` compiles to element + fused push op (take, push
    // reusing the owned `Vec`, store back): zero clones on the steady path.
    // `x = f(x, ...)` sets `move_take` so the single `x` load takes instead
    // of cloning. Static eligibility comes from
    // `zz_frontend::move_elide::classify_self_assign`; the gates here
    // are VM-specific (see each helper).

    /// A move-take home: frame slot or env binding name.
    fn move_home_of(&self, key: &str) -> Option<TakeHome> {
        for local in self.locals.iter().rev() {
            if local.name == key {
                if local.in_env {
                    return Some(TakeHome::Env(key.to_string()));
                }
                return Some(TakeHome::Slot(local.slot as u16));
            }
        }
        if self.is_global_key(key) {
            return Some(TakeHome::Env(key.to_string()));
        }
        None
    }

    /// Module-qualified binding: exactly two segments and known at compile
    /// time (a local entry or a top-level declaration). Anything else is a
    /// field path (or unknown) and stays as written.
    fn is_global_key(&self, key: &str) -> bool {
        key.split('.').count() == 2
            && (self.locals.iter().any(|l| l.name == key) || self.top_globals.contains(key))
    }

    /// `func_info` membership with canonical fallback: seeds hold
    /// `std.*` only, so a bare `module.func` spelling checks its
    /// canonical form too (orphans like `option.unwrap` hit directly).
    fn func_info_contains(&self, name: &str) -> bool {
        LOOKUP_STD_CALLS.with(|c| c.set(c.get() + 1));
        zz_checker::lookup_std(&self.func_info, name).is_some()
    }

    /// `func_info` lookup with canonical fallback (see above).
    fn func_info_get(&self, name: &str) -> Option<FuncInfo> {
        LOOKUP_STD_CALLS.with(|c| c.set(c.get() + 1));
        zz_checker::lookup_std(&self.func_info, name).cloned()
    }

    /// True when a bare `name` call must dispatch straight to the stdlib
    /// native registry via [`Op::CallNative`].
    ///
    /// Mirrors [`Compiler::len_native_spelling`]'s guard set — user
    /// functions (through `func_info`, including the unique `*.name`
    /// suffix form) and local bindings shadow the native — plus the
    /// top-level declaration tables the main compiler owns, so a
    /// promoted or captured top-level binding also keeps the generic
    /// `LoadVar` + `Call` path. Any shadow means exact name resolution
    /// must happen at runtime.
    fn direct_native_call(&self, name: &str) -> bool {
        if self.func_info.contains_key(name)
            || self.promoted_slots.contains_key(name)
            || self.captured_at_top.contains(name)
            || self.locals.iter().any(|l| l.name == name)
        {
            return false;
        }
        self.native_names
            .as_ref()
            .is_some_and(|n| zz_checker::contains_std(n, name))
    }

    /// Canonical free push callee resolving to the real native (not
    /// shadowed by a user func, registered). Returns the spelling.
    /// (`vec.push` plus the method form `xs.push(x)` is the only spelling —
    /// `vec.append` and the bare `append` builtin were removed.)
    fn move_push_native(&self, callee: &Expr) -> Option<String> {
        let spelling = match callee {
            Expr::Ident { name, .. } => name.clone(),
            Expr::Path { parts, .. } => parts.join("."),
            _ => return None,
        };
        if !matches!(spelling.as_str(), "vec.push" | "std.vec.push") {
            return None;
        }
        // Exact match only: user shadowing is by source spelling;
        // canonical seeds must not count as shadowing.
        if self.func_info.contains_key(&spelling) {
            return None;
        }
        if !self
            .native_names
            .as_ref()
            .is_some_and(|n| zz_checker::contains_std(n, &spelling))
        {
            return None;
        }
        // A bare name could be a shadowing local (dotted names cannot be).
        if !spelling.contains('.') && self.locals.iter().any(|l| l.name == spelling) {
            return None;
        }
        Some(spelling)
    }

    /// The element expression of a free push/append call on `var`, read off
    /// the original RHS (so every other name emits exactly as written).
    /// The receiver must spell `var` exactly (bare or identically
    /// qualified): a differently-spelled receiver names another variable.
    fn move_push_elem<'a>(&self, var: &str, value: &'a Expr) -> Option<&'a Expr> {
        let Expr::Call { callee, args, .. } = value else {
            return None;
        };
        if self.move_push_native(callee).is_none() || args.len() != 2 {
            return None;
        }
        match &args[0] {
            Expr::Ident { name, .. } if name == var => Some(&args[1]),
            Expr::Path { parts, .. }
                if parts.len() == 2 && parts[1] == var && self.is_global_key(&parts.join(".")) =>
            {
                Some(&args[1])
            }
            _ => None,
        }
    }

    /// Normalized value copy for classification, or `None` when nothing
    /// qualified needed rewriting (the original can be used directly).
    /// (Targets normalize the same way at their call sites.)
    fn normalize_move_value(&self, value: &Expr) -> Option<Expr> {
        let is_global = |k: &str| self.is_global_key(k);
        unqualify_expr(value, &is_global)
    }

    /// Fused `x = vec.push(x, e)` for an Ident
    /// target. Returns true when emitted (caller pushes the statement
    /// value and returns).
    fn try_emit_move_push_ident(&mut self, name: &str, span: Span, value: &Expr) -> bool {
        let nv = self.normalize_move_value(value);
        let v2 = nv.as_ref().unwrap_or(value);
        let target = Expr::Ident {
            name: name.to_string(),
            span,
            node_id: NodeId::default(),
        };
        if !matches!(
            classify_self_assign(&target, v2),
            Some(MoveKind::VecPush(_))
        ) {
            return false;
        }
        // Method form (`x.push(e)`) goes through the runtime-checked
        // op; free form (`vec.push(x, e)`) has two args and must not
        // route there (its callee also ends in `push`).
        if matches!(value, Expr::Call { callee, args, .. }
            if args.len() == 1 && Self::method_push_name(callee).is_some())
        {
            return self.try_emit_move_method(name, value, span);
        }
        let elem = match self.move_push_elem(name, value) {
            Some(e) => e,
            None => return false,
        };
        let home = match self.move_home_of(name) {
            Some(h) => h,
            None => return false,
        };
        self.compile_expr(elem);
        self.emit(Op::VecPush { home, span });
        true
    }

    /// Check whether `callee` is `vec.insert` / `std.vec.insert` native spelling.
    fn move_insert_native(&self, callee: &Expr) -> bool {
        match callee {
            Expr::Ident { name, .. } => name == "vec.insert" || name == "std.vec.insert",
            Expr::Path { parts, .. } => {
                parts.as_slice() == ["vec", "insert"]
                    || parts.as_slice() == ["std", "vec", "insert"]
            }
            _ => false,
        }
    }

    /// Extract `(index_expr, elem_expr)` from a `vec.insert` call classified
    /// as `MoveKind::VecInsert`.
    fn insert_args<'a>(&self, var: &str, value: &'a Expr) -> Option<(&'a Expr, &'a Expr)> {
        let Expr::Call { callee, args, .. } = value else {
            return None;
        };
        // `vec.insert(x, i, v)` / `std.vec.insert(x, i, v)` — 3-arg free form.
        if args.len() == 3 && self.move_insert_native(callee) {
            match &args[0] {
                Expr::Ident { name, .. } if name == var => Some((&args[1], &args[2])),
                Expr::Path { parts, .. }
                    if parts.len() == 2
                        && parts[1] == var
                        && self.is_global_key(&parts.join(".")) =>
                {
                    Some((&args[1], &args[2]))
                }
                _ => None,
            }
        // `x.insert(i, v)` — 2-arg method form.
        } else if args.len() == 2 && is_insert_method_on(callee, var) {
            Some((&args[0], &args[1]))
        } else {
            None
        }
    }

    /// Fused `x = vec.insert(x, i, v)` / `x = x.insert(i, v)`.
    /// `var` is the bare variable name; `home_key` is the name used to
    /// resolve the slot/env home (bare name for locals, dotted name for
    /// module-qualified top-level bindings). Returns true when emitted.
    fn try_emit_move_insert(
        &mut self,
        var: &str,
        home_key: &str,
        span: Span,
        value: &Expr,
    ) -> bool {
        let nv = self.normalize_move_value(value);
        let v2 = nv.as_ref().unwrap_or(value);
        let target = Expr::Ident {
            name: var.to_string(),
            span,
            node_id: NodeId::default(),
        };
        if !matches!(
            classify_self_insert(&target, v2),
            Some(MoveKind::VecInsert(_))
        ) {
            return false;
        }
        let (idx, elem) = match self.insert_args(var, value) {
            Some(a) => a,
            None => return false,
        };
        let home = match self.move_home_of(home_key) {
            Some(h) => h,
            None => return false,
        };
        // Index first, then element: both observe the slot while intact.
        self.compile_expr(idx);
        self.compile_expr(elem);
        self.emit(Op::VecInsert { home, span });
        true
    }

    /// Take plan for `x = f(x, ...)` on an Ident target: `Some` home when
    /// every static clause holds (the caller sets `move_take`, compiles the
    /// RHS generically, then clears it). Slot homes of uncaptured,
    /// non-top-level locals only: globals are readable by same-module
    /// callees, captured names are scope-shared.
    fn thread_take_home(&self, name: &str, value: &Expr) -> Option<TakeHome> {
        let nv = self.normalize_move_value(value);
        let v2 = nv.as_ref().unwrap_or(value);
        let target = Expr::Ident {
            name: name.to_string(),
            span: Span::default(),
            node_id: NodeId::default(),
        };
        if !matches!(
            classify_self_assign(&target, v2),
            Some(MoveKind::ThreadCall(_))
        ) {
            return None;
        }
        if self.captured.contains(name) {
            return None;
        }
        if self.is_main && self.scope_depth == 0 {
            return None;
        }
        match self.move_home_of(name) {
            Some(TakeHome::Slot(slot)) => Some(TakeHome::Slot(slot)),
            _ => None,
        }
    }

    /// Take plan for `ns.x = f(ns.x, ...)` on a module-global target:
    /// like [`Compiler::thread_take_home`], but the flag key is the
    /// qualified name (consumed by the `compile_path_load` hook). Slot
    /// homes only, and only when no nested function can name the global
    /// (a free reference would have forced it into the environment —
    /// see `captured_at_top` — so a slot home proves callees cannot
    /// observe the transient `Unit`). Shadowing is safe by construction:
    /// the flag matches the exact qualified spelling, so a lookalike
    /// local simply never fires the take and keeps the cloning load.
    fn thread_take_home_path(&self, parts: &[String]) -> Option<(String, TakeHome)> {
        if parts.len() != 2 {
            return None;
        }
        let key = parts.join(".");
        if !self.is_global_key(&key) {
            return None;
        }
        let home = match self.move_home_of(&key) {
            Some(TakeHome::Slot(slot)) => TakeHome::Slot(slot),
            _ => return None,
        };
        if self.captured.contains(&parts[1]) || self.captured.contains(&key) {
            return None;
        }
        if self.is_main && self.scope_depth == 0 {
            return None;
        }
        Some((key, home))
    }

    /// Classify a qualified-global ThreadCall against normalized copies:
    /// the target as its bare name, the RHS unqualified. Returns the bare
    /// var when `parts[1] = f(parts[1]-spelled…, …)` holds every static
    /// clause (single occurrence, callee shape, sibling purity, no early
    /// exits — see `zz_frontend::move_elide`).
    fn thread_classify_path(&self, parts: &[String], value: &Expr, span: Span) -> Option<String> {
        let nv = self.normalize_move_value(value);
        let v2 = nv.as_ref().unwrap_or(value);
        let target = Expr::Ident {
            name: parts[1].clone(),
            span,
            node_id: NodeId::default(),
        };
        match classify_self_assign(&target, v2) {
            Some(MoveKind::ThreadCall(var)) if var == parts[1] => {
                // `vec.insert(x, i, v)` has its own fusion path; don't
                // classify it as a generic thread call.
                if let Expr::Call { callee, .. } = value {
                    if is_insert_callee(callee) {
                        return None;
                    }
                }
                // The single occurrence must spell the target exactly
                // (bare or identically qualified): a differently-spelled
                // occurrence names another variable.
                let target_path = Expr::Path {
                    parts: parts.to_vec(),
                    span,
                    node_id: NodeId::default(),
                };
                let single_ok = match value {
                    Expr::Call { args, .. } => {
                        args.iter()
                            .filter(|a| Self::same_surface(a, &target_path))
                            .count()
                            + usize::from(matches!(
                                value,
                                Expr::Call { callee, .. } if Self::same_surface(callee, &target_path)
                            ))
                            == 1
                    }
                    _ => false,
                };
                single_ok.then_some(var)
            }
            _ => None,
        }
    }

    /// Same surface: bare idents match by name, paths by exact parts.
    /// Move emission requires the receiver to spell the target exactly —
    /// a differently-spelled occurrence names another variable (e.g. a
    /// shadowing local vs. a module-global twin).
    fn same_surface(a: &Expr, b: &Expr) -> bool {
        match (a, b) {
            (Expr::Ident { name: n1, .. }, Expr::Ident { name: n2, .. }) => n1 == n2,
            (Expr::Path { parts: p1, .. }, Expr::Path { parts: p2, .. }) => p1 == p2,
            _ => false,
        }
    }

    /// Receiver key for method takes: bare or dotted single reference, as
    /// written. Complex receivers have no home op and fall back.
    fn method_home_key(callee: &Expr) -> Option<String> {
        match callee {
            Expr::Path { parts, .. } if parts.len() == 2 => Some(parts[0].clone()),
            Expr::Field { obj, .. } => match obj.as_ref() {
                Expr::Ident { name, .. } => Some(name.clone()),
                Expr::Path { parts, .. } if parts.len() == 1 => Some(parts[0].clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Method name for method takes (`push` on the VM, which returns the
    /// new array).
    fn method_push_name(callee: &Expr) -> Option<String> {
        match callee {
            Expr::Path { parts, .. } if parts.len() == 2 => {
                if parts[1] == "push" {
                    Some(parts[1].clone())
                } else {
                    None
                }
            }
            Expr::Field { name, .. } if name == "push" => Some(name.clone()),
            _ => None,
        }
    }

    /// Fused method push-assign (`x = x.push(e)`): runtime-checked receiver (arrays go in place,
    /// anything else takes the generic call with write-back). Needs no
    /// capture guards — the home is restored before any user code runs.
    /// Returns true when emitted.
    fn try_emit_move_method(&mut self, target_key: &str, value: &Expr, span: Span) -> bool {
        let Expr::Call {
            callee,
            args,
            named,
            ..
        } = value
        else {
            return false;
        };
        if !named.is_empty() || args.len() != 1 {
            return false;
        }
        let (method, rx_key) = match (
            Self::method_push_name(callee),
            Self::method_home_key(callee),
        ) {
            (Some(m), Some(k)) => (m, k),
            _ => return false,
        };
        if rx_key != target_key {
            return false;
        }
        // Dotted stdlib natives (`fs.remove(x)`) are real calls, not
        // array-method takes (checked via the joined callee below).
        let home = match self.move_home_of(&rx_key) {
            Some(h) => h,
            None => return false,
        };
        // A joined dotted call that resolves to a native is never a
        // receiver-method take (`fs.remove(x)`, either callee shape).
        let joined = match callee.as_ref() {
            Expr::Path { parts, .. } if parts.len() == 2 => Some(parts.join(".")),
            Expr::Field { obj, name, .. } => match obj.as_ref() {
                Expr::Ident { name: o, .. } => Some(format!("{o}.{name}")),
                Expr::Path { parts, .. } if parts.len() == 1 => {
                    Some(format!("{}.{name}", parts[0]))
                }
                _ => None,
            },
            _ => None,
        };
        if joined.is_some_and(|j| {
            self.native_names
                .as_ref()
                .is_some_and(|n| zz_checker::contains_std(n, &j))
        }) {
            return false;
        }
        self.compile_expr(&args[0]);
        self.emit(Op::VecPushMethod { home, method, span });
        true
    }

    /// Fused field push/append-assign (`s.f = vec.push(s.f, e)`).
    /// Returns true when emitted.
    fn try_emit_move_field(&mut self, obj: &str, field: &str, value: &Expr, span: Span) -> bool {
        let elem = match value {
            // Receiver of `vec.push`/`append` is args[0]; spelling-identity
            // below pins its exact surface.
            Expr::Call { callee, args, .. }
                if args.len() == 2 && self.move_push_native(callee).is_some() =>
            {
                let receiver_ok = match &args[0] {
                    Expr::Path { parts: rp, .. } => rp.len() == 2 && rp[0] == obj && rp[1] == field,
                    Expr::Field {
                        obj: o, name: n, ..
                    } => {
                        n.as_str() == field
                            && matches!(o.as_ref(), Expr::Ident { name: on, .. } if on.as_str() == obj)
                    }
                    _ => false,
                };
                if !receiver_ok {
                    return false;
                }
                &args[1]
            }
            _ => return false,
        };
        let home = match self.move_home_of(obj) {
            Some(h) => h,
            None => return false,
        };
        self.compile_expr(elem);
        self.emit(Op::VecPushField {
            home,
            field: field.to_string(),
            span,
        });
        true
    }

    /// Window purity for take-restore field ops (#242): no
    /// closures/spawns (deferred observation of the transient), no
    /// early exits (the store must run), and no reference to the home
    /// in any form (bare, path head, or field root — the window runs
    /// with the home taken). Calls are allowed: siblings evaluate
    /// pre-take with the home intact, matching `VecPushField` order.
    fn move_window_clean(&self, e: &Expr, home: &str) -> bool {
        !has_closure_or_spawn(e) && !has_early_exit(e) && !has_assignment_to(e, home)
    }

    /// True when `e` is exactly the field path `(obj, field)` (either
    /// surface spelling).
    fn is_exact_field(e: &Expr, obj: &str, field: &str) -> bool {
        match e {
            Expr::Path { parts, .. } => parts.len() == 2 && parts[0] == obj && parts[1] == field,
            Expr::Field { obj: o, name, .. } => {
                name == field && matches!(o.as_ref(), Expr::Ident { name: n, .. } if n == obj)
            }
            _ => false,
        }
    }

    /// Split `obj` of a field target into a takeable home name: bare
    /// `Ident` or len-2 `Path` (dotted homes stay generic).
    fn field_home_obj(obj: &Expr) -> Option<&str> {
        match obj {
            Expr::Ident { name, .. } => Some(name.as_str()),
            Expr::Path { parts, .. } if parts.len() == 2 => Some(parts[0].as_str()),
            _ => None,
        }
    }

    /// `s.f = v` with a clean `v`: `[v] SetFieldTake` (#242).
    fn try_emit_set_field_take(
        &mut self,
        obj: &str,
        field: &str,
        value: &Expr,
        span: Span,
    ) -> bool {
        if !self.move_window_clean(value, obj) {
            return false;
        }
        let home = match self.move_home_of(obj) {
            Some(h) => h,
            None => return false,
        };
        self.compile_expr(value);
        self.emit(Op::SetFieldTake {
            home,
            field: field.to_string(),
            span,
        });
        true
    }

    /// `s.f = s.f OP v` with a clean `v`: `[v] FieldBinopTake` (#242).
    /// The field read must be a direct binary operand (not nested inside
    /// calls) so the take window stays free of user code.
    fn try_emit_field_binop_take(
        &mut self,
        obj: &str,
        field: &str,
        value: &Expr,
        span: Span,
    ) -> bool {
        let Expr::Binary {
            op, left, right, ..
        } = value
        else {
            return false;
        };
        // Short-circuit operators evaluate conditionally; fusing
        // would force the right side and diverge (`eval_binary` cannot
        // even execute them — they lower to jumps).
        if matches!(op, BinOp::And | BinOp::Or | BinOp::Elvis) {
            return false;
        }
        let other = if Self::is_exact_field(left, obj, field) {
            right.as_ref()
        } else {
            return false;
        };
        if !self.move_window_clean(other, obj) {
            return false;
        }
        let home = match self.move_home_of(obj) {
            Some(h) => h,
            None => return false,
        };
        self.compile_expr(other);
        self.emit(Op::FieldBinopTake {
            home,
            field: field.to_string(),
            op: *op,
            span,
        });
        true
    }

    /// `s.f[i] = v` with clean index and value: `[i][v]
    /// SetFieldIndexTake` (#242).
    fn try_emit_set_field_index_take(
        &mut self,
        obj: &str,
        field: &str,
        index: &Expr,
        value: &Expr,
        span: Span,
    ) -> bool {
        if !self.move_window_clean(index, obj) || !self.move_window_clean(value, obj) {
            return false;
        }
        let home = match self.move_home_of(obj) {
            Some(h) => h,
            None => return false,
        };
        self.compile_expr(index);
        self.compile_expr(value);
        self.emit(Op::SetFieldIndexTake {
            home,
            field: field.to_string(),
            span,
        });
        true
    }

    /// Take-restore plain index stores (`a[i] = v`): the base is a direct
    /// home and neither operand can observe or rebind it, so the write can
    /// reach a container with refcount 1 and mutate it in place. Without
    /// this, `set_index` runs `Arc::make_mut` against a value shared with
    /// the slot on every element write, deep-copying the array/dict
    /// (O(n²) fills).
    ///
    /// The strict `move_window_clean` window is what keeps semantics
    /// identical to the generic path: a self-referential store
    /// (`a[0] = a`) must still store a *copy*, which is exactly what the
    /// shared clone produces.
    ///
    /// A frame slot is unreachable from the operands (locals captured by a
    /// closure live in the env instead, so `move_home_of` reports `Env`
    /// for them) — no call can rebind it. An env home *can* be rebound by
    /// a call in the window, and the take happens after both operands
    /// evaluate, so those stay generic unless the window is call-free.
    fn try_emit_set_index_take(
        &mut self,
        obj: &Expr,
        index: &Expr,
        value: &Expr,
        span: Span,
        op: Option<BinOp>,
    ) -> bool {
        let name = match obj {
            Expr::Ident { name, .. } => name.as_str(),
            _ => return false,
        };
        if !self.move_window_clean(index, name) || !self.move_window_clean(value, name) {
            return false;
        }
        let home = match self.move_home_of(name) {
            Some(home) => home,
            None => return false,
        };
        if !matches!(home, TakeHome::Slot(_)) && (has_call(index) || has_call(value)) {
            return false;
        }
        self.compile_expr(index);
        self.compile_expr(value);
        match op {
            Some(op) => self.emit(Op::CompoundIndexTake { home, op, span }),
            None => self.emit(Op::StoreIndexTake { home, span }),
        }
        true
    }

    /// Emit a take-restore index store for a chained-index writeback
    /// (`m[i] = row` where `m` is a direct home).
    ///
    /// Stack on entry: `[row]` — the modified inner value already computed.
    /// Stashes `row`, compiles `index`, then `StoreIndexTake` takes `home`
    /// from its binding, sets `home[index] = row` in place (no clone), and
    /// restores the home. Stack on exit: `[]`. The caller must not recurse
    /// into `compile_write_back(obj)` — the home is already restored.
    fn emit_take_index_writeback(&mut self, home: TakeHome, index: &Expr, span: Span) {
        self.emit(Op::EnterScope);
        self.emit(Op::DefineVar(Self::WRITEBACK_TMP.to_string()));
        self.emit(Op::Pop);
        self.compile_expr(index);
        self.emit(Op::LoadVar(Self::WRITEBACK_TMP.to_string(), span));
        self.emit(Op::StoreIndexTake { home, span });
        self.emit(Op::ExitScope);
    }

    /// `s = s + rhs` take: compile `rhs`, then `StrConcatTake` takes `s`
    /// from its home, appends `rhs` in place (clones if shared), restores.
    /// Stack on entry: []. Stack on exit: [].
    fn try_emit_str_concat_take(&mut self, name: &str, value: &Expr, span: Span) -> bool {
        let Some(MoveKind::StrConcat(var)) = classify_self_concat(
            &Expr::Ident {
                name: name.to_string(),
                span: Span::default(),
                node_id: NodeId::default(),
            },
            value,
        ) else {
            return false;
        };
        assert_eq!(name, var);
        // String self-concat take only applies when the `Add` is string-typed
        // (both operands are `str`). `Int + Int`, `Float + Float`, etc. must
        // use the generic `+` operator; otherwise `StrConcatTake` would apply
        // string concatenation to non-string operands at runtime.
        if !matches!(self.type_of(value.span()), Some(zz_checker::Type::Str)) {
            return false;
        }
        let Expr::Binary { right: rhs, .. } = value else {
            return false;
        };
        let home = match self.move_home_of(name) {
            Some(h) => h,
            None => return false,
        };
        // Env homes reject calls in rhs (mirrors try_emit_set_index_take).
        if !matches!(home, TakeHome::Slot(_)) && has_call(rhs) {
            return false;
        }
        self.compile_expr(rhs);
        self.emit(Op::StrConcatTake { home, span });
        true
    }

    /// `s = "lit" + s` take: compile `rhs` (the literal), then `StrPrependTake`
    /// takes `s` from its home, prepends `rhs` in place via `Arc::get_mut`
    /// when uniquely owned (memmove existing content right, copy rhs to
    /// front; clone otherwise), restores.
    /// Stack on entry: []. Stack on exit: [].
    fn try_emit_str_prepend_take(&mut self, name: &str, value: &Expr, span: Span) -> bool {
        let Some(MoveKind::StrPrepend(var)) = classify_self_prepend(
            &Expr::Ident {
                name: name.to_string(),
                span: Span::default(),
                node_id: NodeId::default(),
            },
            value,
        ) else {
            return false;
        };
        assert_eq!(name, var);
        // String self-prepend take only applies when the `Add` is string-typed
        // (both operands are `str`). `Int + Int`, `Float + Float`, etc. must
        // use the generic `+` operator; otherwise `StrPrependTake` would apply
        // string prepend to non-string operands at runtime.
        if !matches!(self.type_of(value.span()), Some(zz_checker::Type::Str)) {
            return false;
        }
        let Expr::Binary { left: lhs, .. } = value else {
            return false;
        };
        // Left operand is the string literal to prepend (e.g. "x" in "x" + s).
        let Expr::Str { value: _lit, .. } = lhs.as_ref() else {
            return false;
        };
        let home = match self.move_home_of(name) {
            Some(h) => h,
            None => return false,
        };
        // Env homes reject calls in lhs (mirrors try_emit_str_concat_take).
        if !matches!(home, TakeHome::Slot(_)) && has_call(lhs) {
            return false;
        }
        self.compile_expr(lhs);
        self.emit(Op::StrPrependTake { home, span });
        true
    }

    /// Canonical `len` callee spelling resolving to the real native
    /// (not shadowed by a user func or local): mirrors
    /// `move_push_native` discipline.
    fn len_native_spelling(&self, callee: &Expr) -> Option<String> {
        let spelling = match callee {
            Expr::Ident { name, .. } => name.clone(),
            Expr::Path { parts, .. } => parts.join("."),
            _ => return None,
        };
        if !matches!(
            spelling.as_str(),
            "len" | "std.len" | "vec.len" | "std.vec.len"
        ) {
            return None;
        }
        // Exact match only: user shadowing is by source spelling;
        // canonical seeds must not count as shadowing.
        if self.func_info.contains_key(&spelling) {
            return None;
        }
        if !self
            .native_names
            .as_ref()
            .is_some_and(|n| zz_checker::contains_std(n, &spelling))
        {
            return None;
        }
        if !spelling.contains('.') && self.locals.iter().any(|l| l.name == spelling) {
            return None;
        }
        Some(spelling)
    }

    /// `len(s.f)`: `LenField` take-restore read (#242). No purity
    /// requirement beyond resolvability — the op takes, measures, and
    /// restores with no user code in between.
    fn try_emit_len_field(&mut self, expr: &Expr) -> bool {
        let Expr::Call {
            callee,
            args,
            named,
            span,
            ..
        } = expr
        else {
            return false;
        };
        if !named.is_empty() || args.len() != 1 {
            return false;
        }
        if self.len_native_spelling(callee).is_none() {
            return false;
        }
        let (home_name, field) = match &args[0] {
            Expr::Field { obj, name, .. } => match obj.as_ref() {
                Expr::Ident { name: o, .. } => (o.as_str(), name.as_str()),
                _ => return false,
            },
            Expr::Path { parts, .. } if parts.len() == 2 => (parts[0].as_str(), parts[1].as_str()),
            _ => return false,
        };
        let home = match self.move_home_of(home_name) {
            Some(h) => h,
            None => return false,
        };
        self.emit(Op::LenField {
            home,
            field: field.to_string(),
            span: *span,
        });
        true
    }

    /// `s.f[i]` reads with a clean index: `[i] GetFieldIndex` (#242).
    /// Returns true when emitted (caller pushes the statement value and
    /// returns); expression-position callers use the pushed element.
    fn try_emit_get_field_index(&mut self, obj: &Expr, index: &Expr, span: Span) -> bool {
        let (home_name, field) = match obj {
            Expr::Field {
                obj: inner, name, ..
            } => match inner.as_ref() {
                Expr::Ident { name: o, .. } => (o.as_str(), name.as_str()),
                _ => return false,
            },
            Expr::Path { parts, .. } if parts.len() == 2 => (parts[0].as_str(), parts[1].as_str()),
            _ => return false,
        };
        if !self.move_window_clean(index, home_name) {
            return false;
        }
        let home = match self.move_home_of(home_name) {
            Some(h) => h,
            None => return false,
        };
        self.compile_expr(index);
        self.emit(Op::GetFieldIndex {
            home,
            field: field.to_string(),
            span,
        });
        true
    }

    /// `dst = home.field` where home resolves to a slot/env and the field
    /// index is known at compile time: copies the field straight into dst
    /// with no container clone and no stack traffic.
    /// Returns the op to emit, or None to fall back to the generic path.
    fn try_emit_get_field_slot_idx(
        &mut self,
        obj: &Expr,
        field_name: &str,
        dst_slot: u16,
        span: Span,
    ) -> Option<Op> {
        let home_name = match obj {
            Expr::Ident { name, .. } => name.as_str(),
            _ => return None,
        };
        let home = self.move_home_of(home_name)?;
        // Resolve field index from the struct signature.
        let struct_name = match self.type_of(obj.span()) {
            Some(zz_checker::Type::Struct(name, _)) => name.clone(),
            _ => return None,
        };
        let sig = self.structs.as_ref().and_then(|s| s.get(&struct_name))?;
        let field_idx = sig
            .fields
            .iter()
            .position(|(n, _)| n == field_name)
            .map(|i| i as u16)?;
        Some(Op::GetFieldSlotIdx {
            home,
            idx: field_idx,
            dst: dst_slot,
            span,
        })
    }

    /// `dst = arr[idx]` where both operands resolve to slots: single bounds
    /// check, no `normalize_index` call, no `Value` tag loop.
    /// Returns the op to emit, or None to fall back to the generic path.
    fn try_emit_index_int_slot(
        &mut self,
        arr: &Expr,
        idx: &Expr,
        dst_slot: u16,
        span: Span,
    ) -> Option<Op> {
        let arr_slot = self.resolve_expr_slot(arr)?;
        let idx_slot = self.resolve_expr_slot(idx)?;
        // Only fuse for indexable types: Array, Tuple, Str, Bytes, Dict.
        // Other types (Int, Float, Bool, Unit, etc.) fall back to IndexOp
        // which gives the proper runtime type error.
        let ty = self.type_of(arr.span())?;
        if !matches!(
            ty,
            zz_checker::Type::Array(_)
                | zz_checker::Type::Tuple(_)
                | zz_checker::Type::Str
                | zz_checker::Type::Bytes
                | zz_checker::Type::Dict(_, _)
        ) {
            return None;
        }
        // Array/tuple/str/bytes need an Int index (matches get_index).
        // Dicts accept any key type.
        if !matches!(ty, zz_checker::Type::Dict(_, _)) {
            let idx_ty = self.type_of(idx.span())?;
            if !matches!(idx_ty, zz_checker::Type::Int) {
                return None;
            }
        }
        Some(Op::IndexIntSlot {
            arr: arr_slot,
            idx: idx_slot,
            dst: dst_slot,
            span,
            safe: false,
        })
    }

    /// `dst = dict[key]` where key is an int slot: probes DictData with a
    /// precomputed hash + open-addressed table.
    /// Returns the op to emit, or None to fall back to the generic path.
    fn try_emit_index_dict_int(
        &mut self,
        dict: &Expr,
        key: &Expr,
        dst_slot: u16,
        span: Span,
    ) -> Option<Op> {
        let dict_slot = self.resolve_expr_slot(dict)?;
        let key_slot = self.resolve_expr_slot(key)?;
        // Only fuse for int-keyed dicts.
        let Some(zz_checker::Type::Dict(kt, _)) = self.type_of(dict.span()) else {
            return None;
        };
        if !matches!(kt.as_ref(), zz_checker::Type::Int) {
            return None;
        }
        Some(Op::IndexDictInt {
            dict: dict_slot,
            key: key_slot,
            dst: dst_slot,
            span,
        })
    }

    /// Fused push statement (`x.push(e)`): take the home, push reusing the
    /// owned `Vec`, store back. Method homes go through the runtime-checked
    /// op (arrays in place, anything else the generic call).
    /// Returns true when emitted.
    fn try_emit_move_push_stmt(&mut self, e: &Expr) -> bool {
        let Expr::Call {
            callee,
            args,
            named,
            ..
        } = e
        else {
            return false;
        };
        if !named.is_empty() {
            return false;
        }
        let span = e.span();
        // NOTE: the bare `append(x, e)` statement spelling was removed with
        // the builtin — push is `vec.push(x, e)` or the method `x.push(e)`.
        // Method shape (`rx.push(e)`, Path or Field callee).
        if args.len() != 1 {
            return false;
        }
        let (method, rx_key) = match (
            Self::method_push_name(callee),
            Self::method_home_key(callee),
        ) {
            (Some(m), Some(k)) => (m, k),
            _ => return false,
        };
        // Dotted stdlib natives are real calls, never receiver takes.
        if let Expr::Path { parts, .. } = callee.as_ref() {
            if parts.len() == 2
                && self
                    .native_names
                    .as_ref()
                    .is_some_and(|n| zz_checker::contains_std(n, &parts.join(".")))
            {
                return false;
            }
        }
        if let Expr::Field { obj, .. } = callee.as_ref() {
            if let Expr::Ident { name: o, .. } = obj.as_ref() {
                let joined = format!("{o}.{method}");
                if self
                    .native_names
                    .as_ref()
                    .is_some_and(|n| zz_checker::contains_std(n, &joined))
                {
                    return false;
                }
            }
        }
        let home = match self.move_home_of(&rx_key) {
            Some(h) => h,
            None => return false,
        };
        self.compile_expr(&args[0]);
        self.emit(Op::VecPushMethod { home, method, span });
        true
    }

    /// Path-target assign hook (`ns.b = ...`, `s.f = ...`). Returns true
    /// when a fused take was emitted (caller pushes the statement value).
    fn try_emit_move_path(&mut self, parts: &[String], span: Span, value: &Expr) -> bool {
        if parts.len() != 2 {
            return false;
        }
        let key = parts.join(".");
        // Module-global home (`ns.b = vec.push(ns.b, e)`): normalize the
        // value (qualified refs become bare) and classify against the bare
        // target, mirroring the native backend. Struct fields take the
        // `FieldPush` branch below.
        if self.is_global_key(&key) {
            let nv = self.normalize_move_value(value);
            let v2 = nv.as_ref().unwrap_or(value);
            let bare = Expr::Ident {
                name: parts[1].clone(),
                span,
                node_id: NodeId::default(),
            };
            let Some(MoveKind::VecPush(var)) = classify_self_assign(&bare, v2) else {
                return false;
            };
            if var != parts[1] {
                return false;
            }
            // Receiver must spell the target exactly (bare or identically
            // qualified): a differently-spelled occurrence names another
            // variable (shadowing twin).
            let target = Expr::Path {
                parts: parts.to_vec(),
                span,
                node_id: NodeId::default(),
            };
            let receiver_ok = match value {
                Expr::Call { args, .. } => {
                    args.first().is_some_and(|r| Self::same_surface(r, &target))
                }
                _ => false,
            };
            if !receiver_ok {
                return false;
            }
            let home = match self.move_home_of(&key) {
                Some(h) => h,
                None => return false,
            };
            // Method form (`ns.b.push(e)`) goes through the
            // runtime-checked op; free form has two args (see above).
            if matches!(value, Expr::Call { callee, args, .. }
                if args.len() == 1 && Self::method_push_name(callee).is_some())
            {
                return self.try_emit_move_method(&key, value, span);
            }
            let elem = match self.move_push_elem(&var, value) {
                Some(e) => e,
                None => return false,
            };
            self.compile_expr(elem);
            self.emit(Op::VecPush { home, span });
            return true;
        }
        let target = Expr::Path {
            parts: parts.to_vec(),
            span,
            node_id: NodeId::default(),
        };
        let nv = self.normalize_move_value(value);
        let v2 = nv.as_ref().unwrap_or(value);
        // ThreadCall never applies to path targets (globals are readable
        // by same-module callees).
        match classify_self_assign(&target, v2) {
            Some(MoveKind::FieldPush { obj, field }) => {
                // Receiver spelling must equal the target spelling.
                let receiver_ok = match value {
                    Expr::Call { args, .. } => args.first().is_some_and(|r| match r {
                        Expr::Path { parts: rp, .. } => rp == parts,
                        Expr::Field {
                            obj: o, name: n, ..
                        } => {
                            n == &field
                                && matches!(o.as_ref(), Expr::Ident { name: on, .. } if on == &obj)
                        }
                        _ => false,
                    }),
                    _ => false,
                };
                if !receiver_ok {
                    return false;
                }
                self.try_emit_move_field(&obj, &field, value, span)
            }
            _ => false,
        }
    }

    /// Extended peephole for `x = x op N` / `x = x op y` on local slots.
    ///
    /// Returns the fused opcode to emit, or `None` to fall back to the
    /// generic compile path.
    fn try_slot_binop(&self, target: &str, value: &Expr) -> Option<Op> {
        let Expr::Binary {
            op: binop,
            left,
            right,
            ..
        } = value
        else {
            return None;
        };
        // `&&` / `||` / `??` short-circuit: they must stay on the
        // jump-based path, which the fused slot ops cannot express.
        if matches!(
            binop,
            zz_frontend::ast::BinOp::And
                | zz_frontend::ast::BinOp::Or
                | zz_frontend::ast::BinOp::Elvis
        ) {
            return None;
        }
        // NOTE: no static type guard on the result span. The fused slot ops
        // (SlotAddInt, SlotBinaryInt, SlotCmpIntSlot, …) each have a safe VM
        // slow path that falls back to `eval_binary` for non-Int operands, so
        // emitting them for any slot-resolvable operands is correct. This lets
        // fusion fire even when the checker didn't annotate the result span.
        let dst = match self.resolve(target) {
            Resolved::Slot(slot) => slot as u16,
            Resolved::Env | Resolved::State => return None,
        };
        // `x = x + 1` -> SlotInc
        if *binop == zz_frontend::ast::BinOp::Add {
            let is_one = |e: &Expr| matches!(e, Expr::Int { value: 1, .. });
            let (l, r) = (left.as_ref(), right.as_ref());
            if (matches!(l, Expr::Ident { name, .. } if name == target) && is_one(r))
                || (matches!(r, Expr::Ident { name, .. } if name == target) && is_one(l))
            {
                return Some(Op::SlotInc { slot: dst });
            }
            // `x = x + N` -> SlotAddIntImm
            let imm = match (l, r) {
                (Expr::Ident { name, .. }, e) if name == target => int_literal(e),
                (e, Expr::Ident { name, .. }) if name == target => int_literal(e),
                _ => None,
            };
            if let Some(imm) = imm {
                return Some(Op::SlotAddIntImm { dst, imm });
            }
        }
        // `x = x - 1` -> SlotSubIntImm(1)
        if *binop == zz_frontend::ast::BinOp::Sub {
            let (l, r) = (left.as_ref(), right.as_ref());
            let is_one = |e: &Expr| matches!(e, Expr::Int { value: 1, .. });
            if (matches!(l, Expr::Ident { name, .. } if name == target) && is_one(r))
                || (matches!(r, Expr::Ident { name, .. } if name == target) && is_one(l))
            {
                return Some(Op::SlotSubIntImm { dst, imm: 1 });
            }
            // `x = x - N` -> SlotSubIntImm
            let imm = match (l, r) {
                (Expr::Ident { name, .. }, e) if name == target => int_literal(e),
                (e, Expr::Ident { name, .. }) if name == target => int_literal(e),
                _ => None,
            };
            if let Some(imm) = imm {
                return Some(Op::SlotSubIntImm { dst, imm });
            }
        }
        // `x = x * N` -> SlotMulIntImm
        if *binop == zz_frontend::ast::BinOp::Mul {
            let (l, r) = (left.as_ref(), right.as_ref());
            let imm = match (l, r) {
                (Expr::Ident { name, .. }, e) if name == target => int_literal(e),
                (e, Expr::Ident { name, .. }) if name == target => int_literal(e),
                _ => None,
            };
            if let Some(imm) = imm {
                return Some(Op::SlotMulIntImm { dst, imm });
            }
        }
        // `x = x + y` -> SlotAddInt (existing)
        if let Some((d, s)) = self.try_slot_add(target, value) {
            return Some(Op::SlotAddInt { dst: d, src: s });
        }
        // 3-address: `x = y op z` / `x = y op N` / `x = N op y` where the
        // target is NOT one of the operands. Covers any integer BinOp
        // (add/sub/mul/div/rem/power/comparisons): earlier rules handled the
        // in-place `x = x op ...` forms; this is the general form.
        let (l, r) = (left.as_ref(), right.as_ref());
        let target_slot = self.resolve_expr_slot(&Expr::Ident {
            name: target.to_string(),
            span: Span::default(),
            node_id: NodeId::default(),
        });
        let lhs = self.resolve_expr_slot(l);
        let rhs = self.resolve_expr_slot(r);
        let lhs_imm = int_literal(l);
        let rhs_imm = int_literal(r);
        // y op z (both slots)
        if let (Some(d), Some(a), Some(b)) = (target_slot, lhs, rhs) {
            return Some(Op::SlotBinaryInt {
                dst: d,
                lhs: a,
                rhs: b,
                op: *binop,
            });
        }
        // y op N
        if let (Some(d), Some(a), Some(imm)) = (target_slot, lhs, rhs_imm) {
            if imm != 1 || *binop != zz_frontend::ast::BinOp::Add {
                return Some(Op::SlotBinaryIntImm {
                    dst: d,
                    lhs: a,
                    imm,
                    op: *binop,
                });
            }
        }
        // N op y — the fused op always evaluates `slot op imm`, so it is
        // only valid when op is commutative. Fusing e.g. `0 - x` would
        // silently flip it to `x - 0`. Non-commutative cases fall back
        // to the generic path. (`&`/`|`/`^` commute over ints, and the
        // checker pins bitwise operands to int, so they fuse safely;
        // shifts never fuse here.)
        if let (Some(d), Some(imm), Some(b)) = (target_slot, lhs_imm, rhs) {
            if (imm != 1 || *binop != zz_frontend::ast::BinOp::Add)
                && matches!(
                    binop,
                    zz_frontend::ast::BinOp::Add
                        | zz_frontend::ast::BinOp::Mul
                        | zz_frontend::ast::BinOp::BitAnd
                        | zz_frontend::ast::BinOp::BitOr
                        | zz_frontend::ast::BinOp::BitXor
                )
            {
                return Some(Op::SlotBinaryIntImm {
                    dst: d,
                    lhs: b,
                    imm,
                    op: *binop,
                });
            }
        }
        None
    }

    /// Fused chain for a nested **left spine**: `x = ((x op a) op b) op c`.
    ///
    /// [`Compiler::try_slot_binop`] fuses one level only: every operand must
    /// resolve directly to a slot or literal, so `s = (s + i) % 7` falls back
    /// to six generic ops (`LoadSlot LoadSlot IntAdd PushConst IntRem
    /// StoreSlot`). A scratch slot would cover the general case; this covers
    /// the common one without it: when the target is read exactly once (the
    /// innermost step) the half-built value can live **in the target slot
    /// itself**, because every fused op reads both operands before writing
    /// `dst`. If a later step could read the target — `x = (x + i) + x` —
    /// `count_refs` is 2 and the chain is rejected, since that read must see
    /// the *old* value.
    ///
    /// Returns the ops to emit in order, or `None` to fall back to the
    /// generic expression path (nothing is emitted speculatively).
    fn try_slot_binop_chain(&self, target: &str, value: &Expr) -> Option<Vec<Op>> {
        // Flatten the left spine: `(((x op a) op b) op c)` -> [c, b, a] steps.
        let mut spine: Vec<(BinOp, &Expr, Span)> = Vec::new();
        let mut cur = unparen(value);
        while let Expr::Binary {
            op,
            left,
            right,
            span,
            ..
        } = cur
        {
            spine.push((*op, unparen(right), *span));
            cur = unparen(left);
        }
        if spine.len() < 2 {
            return None;
        }
        // The innermost left operand must be the target itself.
        let Expr::Ident { name, .. } = cur else {
            return None;
        };
        if name != target {
            return None;
        }
        // The target must be read exactly once across the whole RHS: every
        // later read would observe the half-built value.
        if count_refs(value, target) != 1 {
            return None;
        }
        let dst = match self.resolve(target) {
            Resolved::Slot(slot) => slot as u16,
            Resolved::Env | Resolved::State => return None,
        };
        // Innermost first: op 1 consumes the old target, each later op
        // consumes the value the previous one left in `dst`.
        spine.reverse();
        let mut ops = Vec::with_capacity(spine.len());
        for (op, right, span) in spine {
            // Same demand as the flat peephole: the step must be statically
            // Int, or the int fast path would be a guess.
            if !matches!(self.type_of(span), Some(zz_checker::Type::Int)) {
                return None;
            }
            if let Some(rhs) = self.resolve_expr_slot(right) {
                ops.push(Op::SlotBinaryInt {
                    dst,
                    lhs: dst,
                    rhs,
                    op,
                });
                continue;
            }
            let imm = int_literal(right)?;
            if op == BinOp::Add && imm == 1 {
                ops.push(Op::SlotInc { slot: dst });
            } else {
                ops.push(Op::SlotBinaryIntImm {
                    dst,
                    lhs: dst,
                    imm,
                    op,
                });
            }
        }
        Some(ops)
    }

    fn resolve_expr_slot(&self, e: &Expr) -> Option<u16> {
        match e {
            Expr::Ident { name, .. } => {
                // Frame locals (functions/blocks) take precedence; top-level
                // promoted slots are module globals.
                for local in self.locals.iter().rev() {
                    if local.name == *name {
                        return if local.in_env {
                            None
                        } else {
                            Some(local.slot as u16)
                        };
                    }
                }
                self.promoted_slots.get(name).copied().map(|s| s as u16)
            }
            // Namespaced top-level slot: `ns.var` resolves to a slot when the
            // full dotted name is a promoted local.
            Expr::Path { parts, .. } => {
                let full = parts.join(".");
                for local in self.locals.iter().rev() {
                    if local.name == full {
                        return if local.in_env {
                            None
                        } else {
                            Some(local.slot as u16)
                        };
                    }
                }
                self.promoted_slots.get(&full).copied().map(|s| s as u16)
            }
            _ => None,
        }
    }

    /// Path-target variant of [`Compiler::try_slot_binop`] for namespaced
    /// top-level slots (`ns.sum = ns.sum + i`).
    fn try_slot_binop_path(&self, target_parts: &[String], value: &Expr) -> Option<Op> {
        let Expr::Binary {
            op: binop,
            left,
            right,
            ..
        } = value
        else {
            return None;
        };
        // NOTE: no static type guard on the result span. The fused slot ops
        // (SlotInc, SlotAddIntImm, SlotAddInt) each have a safe VM slow path
        // that falls back to `eval_binary` for non-Int operands, so emitting
        // them for any slot-resolvable operands is correct. This lets fusion
        // fire for module-qualified top-level targets (`ns.x = ns.x + y`),
        // whose binary span the checker doesn't annotate.
        let full = target_parts.join(".");
        let dst = match self.resolve(&full) {
            Resolved::Slot(slot) => slot as u16,
            Resolved::Env | Resolved::State => return None,
        };
        // `ns.sum = ns.sum + 1` -> SlotInc
        if *binop == zz_frontend::ast::BinOp::Add {
            let is_one = |e: &Expr| matches!(e, Expr::Int { value: 1, .. });
            let (l, r) = (left.as_ref(), right.as_ref());
            let is_target = |e: &Expr| match e {
                Expr::Ident { name, .. } => name == &full,
                Expr::Path { parts, .. } => parts.join(".") == full,
                _ => false,
            };
            if (is_target(l) && is_one(r)) || (is_target(r) && is_one(l)) {
                return Some(Op::SlotInc { slot: dst });
            }
            // `ns.sum = ns.sum + N` -> SlotAddIntImm
            let imm = match (l, r) {
                (e, other) if is_target(e) => int_literal(other),
                (other, e) if is_target(e) => int_literal(other),
                _ => None,
            };
            if let Some(imm) = imm {
                return Some(Op::SlotAddIntImm { dst, imm });
            }
        }
        // `ns.sum = ns.sum + y` -> SlotAddInt
        if *binop == zz_frontend::ast::BinOp::Add {
            let (l, r) = (left.as_ref(), right.as_ref());
            let is_target = |e: &Expr| match e {
                Expr::Ident { name, .. } => name == &full,
                Expr::Path { parts, .. } => parts.join(".") == full,
                _ => false,
            };
            let src = if is_target(l) {
                self.resolve_expr_slot(r)
            } else if is_target(r) {
                self.resolve_expr_slot(l)
            } else {
                None
            };
            if let Some(src) = src {
                return Some(Op::SlotAddInt { dst, src });
            }
        }
        None
    }

    /// Peephole for `if`/`while` conditions: a comparison whose operands
    /// resolve to local slots (one side may be an int literal) and whose
    /// left operand is typed Int.
    ///
    /// `<` keeps the slightly cheaper `SlotLessInt*` pair; the other five
    /// operators use the generalized `SlotCmpInt*` pair. Literal-on-the-left
    /// shapes are normalized by mirroring the operator (`N < x` == `x > N`),
    /// so `0 < x` fuses as well as `x > 0`.
    fn try_slot_compare(&mut self, value: &Expr) -> Option<Op> {
        self.slot_compare(value, true)
    }

    /// Shared body of [`try_slot_compare`](Self::try_slot_compare).
    ///
    /// `allow_const` gates the constant-pool form (`SlotCmpConst`), which
    /// pushes a constant as a side effect. A caller that may discard the
    /// result — the branch fusion, for non-`Int` literals — passes `false`
    /// so it does not leave an unreferenced entry in the pool.
    fn slot_compare(&mut self, value: &Expr, allow_const: bool) -> Option<Op> {
        let Expr::Binary {
            op: binop,
            left,
            right,
            ..
        } = value
        else {
            return None;
        };
        // Fusion looks through redundant parens; spans stay on the AST.
        let left = unparen(left);
        let right = unparen(right);
        // Comparison guard: `if a + b` / `if a and b` keep the generic path
        // (the fused ops would push the right value, but `and`/`or` owe
        // short-circuiting, which a two-operand compare does not express).
        let flipped = flip_compare(*binop)?;
        // Any slot-vs-slot / slot-vs-`Int` shape stays behind the `Int` type
        // guard (the fused ops are integer fast paths). The constant-pool
        // form below is also what string/float literals use, so it doubles
        // as the `Eq`/`Ne` fusion for non-`Int` slots — those two are total,
        // so the generic fallback can never fail on them.
        let left_int = matches!(self.type_of(left.span()), Some(zz_checker::Type::Int));
        let slot_of = |e: &Expr| match e {
            Expr::Ident { name, .. } => match self.resolve(name) {
                Resolved::Slot(slot) => Some(slot as u16),
                Resolved::Env | Resolved::State => None,
            },
            Expr::Path { parts, .. } => match self.resolve(&parts.join(".")) {
                Resolved::Slot(slot) => Some(slot as u16),
                Resolved::Env | Resolved::State => None,
            },
            _ => None,
        };
        let imm_of = int_literal;

        // `a op b`, both in slots.
        if left_int {
            if let (Some(a), Some(b)) = (slot_of(left), slot_of(right)) {
                return Some(match *binop {
                    BinOp::Lt => Op::SlotLessIntSlot { a, b },
                    // `a > b` is equivalent to `b < a`.
                    BinOp::Gt => Op::SlotLessIntSlot { a: b, b: a },
                    op => Op::SlotCmpIntSlot { a, b, op },
                });
            }
            // `a op N`, literal on the right.
            if let (Some(a), Some(imm)) = (slot_of(left), imm_of(right)) {
                return Some(match *binop {
                    BinOp::Lt => Op::SlotLessIntImm { a, imm },
                    op => Op::SlotCmpIntImm { a, imm, op },
                });
            }
            // `N op a`, literal on the left: mirror into `a flipped(op) N`.
            if let (Some(imm), Some(a)) = (imm_of(left), slot_of(right)) {
                return Some(match flipped {
                    BinOp::Lt => Op::SlotLessIntImm { a, imm },
                    op => Op::SlotCmpIntImm { a, imm, op },
                });
            }
        }
        // `a op c` / `c op a` with a non-`Int` literal (string, float,
        // bool): the value lives in the constant pool, so the comparison can
        // still be one op instead of `LoadSlot PushConst BinOp`.
        if !allow_const {
            return None;
        }
        let total = matches!(binop, BinOp::Eq | BinOp::Ne);
        if !left_int && !total && !self.comparable_pair(left, right) {
            return None;
        }
        let (a, lit, op) = match (slot_of(left), const_literal(right)) {
            (Some(a), Some(lit)) => (a, lit, *binop),
            _ => match (const_literal(left), slot_of(right)) {
                (Some(lit), Some(a)) => (a, lit, flipped),
                _ => return None,
            },
        };
        let k = self.push_const(lit);
        Some(Op::SlotCmpConst { a, k, op })
    }

    /// Jump form of [`try_slot_compare`](Self::try_slot_compare): the same
    /// resolution, emitted as a single conditional branch.
    ///
    /// `SlotLessInt*` are the `<` specialisations of the general compares, so
    /// they fold into the same ops with `op: Lt`. Non-`Int` literals
    /// (`SlotCmpConst`) keep the two-op shape: their constant would have to
    /// ride along in the jump.
    fn try_slot_compare_jump(&mut self, cond: &Expr, span: Span) -> Option<Op> {
        let int_op = |a: u16, imm: i64, op: BinOp| Op::JumpIfFalseSlotCmpIntImm {
            a,
            imm,
            op,
            target: 0,
            span,
        };
        match self.slot_compare(cond, false)? {
            Op::SlotCmpIntImm { a, imm, op } => Some(int_op(a, imm, op)),
            Op::SlotCmpIntSlot { a, b, op } => Some(Op::JumpIfFalseSlotCmpIntSlot {
                a,
                b,
                op,
                target: 0,
                span,
            }),
            Op::SlotLessIntImm { a, imm } => Some(int_op(a, imm, BinOp::Lt)),
            Op::SlotLessIntSlot { a, b } => Some(Op::JumpIfFalseSlotCmpIntSlot {
                a,
                b,
                op: BinOp::Lt,
                target: 0,
                span,
            }),
            _ => None,
        }
    }

    /// Compile a condition that branches when it is false, returning the
    /// jump's pc for [`patch_jump`](Self::patch_jump).
    ///
    /// A slot comparison fuses into the branch when the shape allows it
    /// (`if i < n` in a hot loop); everything else keeps the
    /// compare-then-`jfb` shape.
    fn emit_cond_jump(&mut self, cond: &Expr, span: Span) -> usize {
        if let Some(op) = self.try_slot_compare_jump(cond, span) {
            let pos = self.chunk.code.len();
            // Net 0: the fused branch reads its slots directly, replacing
            // the compare (+1) and the `jfb` (-1) it stands for.
            self.chunk.spans.push(span);
            self.chunk.code.push(op);
            return pos;
        }
        if let Some(op) = self.try_slot_compare(cond) {
            self.emit(op);
        } else {
            self.compile_expr(cond);
        }
        self.emit_jump(JumpKind::IfFalseBool(span))
    }

    /// Peephole for integer arithmetic in *value* position: `slot op Int`
    /// pushes the result in one dispatch instead of `LoadSlot PushConst
    /// IntOp`.
    ///
    /// [`SlotBinaryIntImm`](Op::SlotBinaryIntImm) covers assignments (it
    /// needs a destination slot); arguments, initialisers and `return`
    /// discard the destination, so before this every argument of
    /// `fib(n - 1)` cost three ops.
    fn try_push_slot_int(&mut self, value: &Expr) -> Option<Op> {
        let Expr::Binary {
            op: binop,
            left,
            right,
            ..
        } = value
        else {
            return None;
        };
        if !matches!(
            binop,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem
        ) {
            return None;
        }
        let left = unparen(left);
        let right = unparen(right);
        // Same `Int` guard as the other fused ops: the fast path is only
        // sound when the checker typed the operand.
        if !matches!(self.type_of(left.span()), Some(zz_checker::Type::Int)) {
            return None;
        }
        let a = match left {
            Expr::Ident { name, .. } => match self.resolve(name) {
                Resolved::Slot(slot) => slot as u16,
                Resolved::Env | Resolved::State => return None,
            },
            Expr::Path { parts, .. } => match self.resolve(&parts.join(".")) {
                Resolved::Slot(slot) => slot as u16,
                Resolved::Env | Resolved::State => return None,
            },
            _ => return None,
        };
        Some(Op::PushSlotIntImm {
            a,
            imm: int_literal(right)?,
            op: *binop,
            span: value.span(),
        })
    }

    fn compile_path_load(&mut self, parts: &[String], span: Span, node_id: NodeId) {
        // Checker-resolved field slot: load the receiver once, then index the
        // field slot directly with `GetFieldIdx` instead of the named
        // `GetField` lookup. The receiver is `parts[..len-1]` (e.g. `s` for
        // `s.x`); it is compiled with a synthetic node id so the lookup does
        // not recurse into this same resolution.
        if let Some(zz_checker::Resolution::FieldIndex { index, .. }) = self.resolution(node_id) {
            let index = *index; // copy out, ending the borrow of self.resolutions
            if parts.len() >= 2 {
                let receiver = Expr::Path {
                    parts: parts[..parts.len() - 1].to_vec(),
                    span,
                    node_id: NodeId::default(),
                };
                self.compile_expr(&receiver);
                self.emit(Op::GetFieldIdx(index as u16, span));
                return;
            }
        }
        // State binding: read from the state registry under the full dotted
        // name (`test_state3.hits`). Must be checked before slot resolution
        // because `resolve(&full)` returns `Resolved::State`, not `Resolved::Slot`.
        let full = parts.join(".");
        if self.state_names.contains(&full) {
            self.emit(Op::LoadState(full.clone(), span));
            return;
        }
        // State-name path like `p.x` where `p` is a state binding: load the
        // state value, then walk fields to the leaf. State bindings live in
        // the shared registry, not in slots or env.
        if parts.len() > 1 && self.state_names.contains(&parts[0]) {
            self.emit(Op::LoadState(parts[0].clone(), span));
            for part in &parts[1..] {
                self.emit(Op::GetField(part.clone(), span));
            }
            return;
        }
        // A top-level var promoted to a slot is declared under its full
        // dotted name (`add_to_1M.sum`); resolve the joined name first.
        // Move-take: the single global load in `ns.x = f(ns.x, ...)`
        // takes instead of cloning (flag set by the Assign arm; the home
        // must still match, guarding against shadowed lookalikes).
        if let Some((flag_key, flag_home)) = self.move_take.clone() {
            if flag_key == full {
                let home = match self.resolve(&full) {
                    Resolved::Slot(slot) => TakeHome::Slot(slot as u16),
                    Resolved::Env => TakeHome::Env(full.clone()),
                    Resolved::State => return,
                };
                if home == flag_home {
                    self.move_take = None;
                    match home {
                        TakeHome::Slot(slot) => self.emit(Op::TakeSlot(slot)),
                        TakeHome::Env(n) => self.emit(Op::TakeVar(n, span)),
                    }
                    return;
                }
            }
        }
        if let Resolved::Slot(slot) = self.resolve(&full) {
            self.emit(Op::LoadSlot(slot as u16));
        } else if let Resolved::Slot(slot) = self.resolve(&parts[0]) {
            self.emit(Op::LoadSlot(slot as u16));
            for part in &parts[1..] {
                self.emit(Op::GetField(part.clone(), span));
            }
        } else {
            self.emit(Op::LoadPath(parts.to_vec(), span));
        }
    }

    fn compile_path_store(&mut self, parts: &[String], span: Span) {
        let full = parts.join(".");
        // State binding: store to the state registry under the full dotted
        // name (`test_state3.hits`). Must be checked before slot resolution
        // because `resolve(&full)` returns `Resolved::State`, not `Resolved::Slot`.
        if self.state_names.contains(&full) {
            self.emit(Op::StoreState(full.clone(), span));
            return;
        }
        // State-name path like `p.x` where `p` is a state binding: load the
        // state value, set the field, then store back to the registry. The
        // new value is already on the stack (compiled by the caller).
        //
        // `GetField` yields a clone and `SetField` detaches on write, so
        // every intermediate level must be written back into its parent
        // (deepest first) before the root goes back to the registry. Without
        // the loop below, `cfg.inner.v = ...` stored the *inner* struct into
        // the `cfg` slot, so later `cfg.x` read an `Inner` and failed.
        //
        // State bindings are not in `TakeHome` (they live in the registry),
        // so this path keeps the clone-based walk-back-up.
        if parts.len() > 1 && self.state_names.contains(&parts[0]) {
            self.emit(Op::LoadState(parts[0].clone(), span));
            for part in &parts[1..parts.len() - 1] {
                self.emit(Op::GetField(part.clone(), span));
            }
            self.emit(Op::SetField(parts.last().unwrap().clone(), span));
            for i in (1..parts.len() - 1).rev() {
                self.emit(Op::LoadState(parts[0].clone(), span));
                for part in &parts[1..i] {
                    self.emit(Op::GetField(part.clone(), span));
                }
                self.emit(Op::SetField(parts[i].clone(), span));
            }
            self.emit(Op::StoreState(parts[0].clone(), span));
            return;
        }
        // A top-level variable is compiled under its full dotted name
        // (`t3.found`) and promoted to a frame slot under that name. The
        // module root `t3` is not an env binding, so `resolve("t3")` yields
        // `Resolved::Env` only as the unknown-name default — it must not be
        // treated as an env home. Resolve the full dotted name first so the
        // store lands in the promoted slot directly.
        if let Resolved::Slot(slot) = self.resolve(&full) {
            self.emit(Op::StoreSlot(slot as u16));
            return;
        }
        // Root is a direct home (slot or env): take the root once, navigate
        // the field chain by reference (no intermediate clones), set the
        // deepest field, and restore the root. Replaces the O(depth)
        // clone-based LoadSlot + GetField + SetField + walk-back-up with a
        // single StorePathTake.
        if parts.len() > 1 {
            if let Resolved::Slot(slot) = self.resolve(&parts[0]) {
                self.emit(Op::StorePathTake {
                    home: TakeHome::Slot(slot as u16),
                    parts: parts.to_vec(),
                    span,
                });
                return;
            }
            if let Resolved::Env = self.resolve(&parts[0]) {
                // Only treat parts[0] as an env home when it is a confirmed
                // env binding (a captured/local variable). An unknown name —
                // such as the module root of a module-qualified top-level var
                // (`t6.plain`) — resolves to Env by default but is not an env
                // binding, so StorePathTake { Env(...) } would fail at
                // runtime with `undefined variable <module>`. Fall through to
                // StorePath -> assign_path instead, which resolves
                // `module.var` through the environment.
                let parts0_is_env_binding =
                    self.locals.iter().any(|l| l.name == parts[0] && l.in_env);
                if parts0_is_env_binding {
                    self.emit(Op::StorePathTake {
                        home: TakeHome::Env(parts[0].clone()),
                        parts: parts.to_vec(),
                        span,
                    });
                    return;
                }
            }
        }
        // Fallback: `StorePath` walks the path via `assign_path`, which
        // clones intermediate levels. Used for roots that are not direct
        // homes (e.g. field-rooted paths like `s.f.g = v`).
        self.emit(Op::StorePath(parts.to_vec(), span));
    }

    fn scope_declares_captured(&self, block: &Block) -> bool {
        block.stmts.iter().any(|s| match s {
            Stmt::Decl { name, .. } => self.captured.contains(&name.name),
            // Destructured bindings always live in the environment (see
            // `compile_destructure`): the block needs its own scope so they
            // don't leak into — or clobber — the enclosing environment.
            Stmt::Destructure { pat, .. } => pattern_binds(pat),
            _ => false,
        })
    }

    /// Are both operands of a *non-total* comparison statically ordered?
    ///
    /// `Eq`/`Ne` are total, so the const-pool fusion needs no evidence. `Lt`
    /// and friends can raise (mixed or opaque operands) and the fused op
    /// falls back with `Span::default()`, so only pairs whose types the
    /// checker can order (`int`/`float`/`str` — the same set the generic
    /// path compares) take the fused form.
    fn comparable_pair(&self, left: &Expr, right: &Expr) -> bool {
        use zz_checker::Type::*;
        matches!(
            (self.type_of(left.span()), self.type_of(right.span())),
            (Some(Int), Some(Int | Float))
                | (Some(Float), Some(Int | Float))
                | (Some(Str), Some(Str))
        )
    }

    /// Is `e` statically `Bool`? Used to skip the `Truthy` coercion when the
    /// value already is the branch condition.
    fn is_bool(&self, e: &Expr) -> bool {
        matches!(
            self.type_of(unparen(e).span()),
            Some(zz_checker::Type::Bool)
        )
    }

    fn push_const(&mut self, v: Value) -> u32 {
        self.chunk.constants.push(v);
        (self.chunk.constants.len() - 1) as u32
    }

    fn emit_const(&mut self, v: Value) {
        let idx = self.push_const(v);
        self.emit(Op::PushConst(idx));
    }

    /// The `Unit` a value-producing statement leaves as its *statement* value.
    ///
    /// Assignments and compound assignments push a placeholder `Unit` nobody
    /// ever reads. Whatever owns the statement consumes it: a container pops
    /// it (`Op::Pop` for `StmtValue::Discard`), a loop drops it as its result.
    /// When the owner has already said the value is dead (`value_discarded`),
    /// pushing it is pure work — skip the push and report `None`, which tells
    /// the container no `Op::Pop` is owed. Both ops vanish together, so
    /// `stack_height` and the runtime stack stay balanced.
    ///
    /// Deciding here, *before* the statement's ops exist, is what makes this
    /// safe. An op-stream peephole that deletes an already-emitted `PushConst`
    /// can be aimed at by a forward branch (`jmp`/`jfb` patched to that
    /// position) and silently unbalance the other arm; a decision here changes
    /// the emission itself, so every later jump target is patched knowing the
    /// final layout.
    fn stmt_unit(&mut self, value_discarded: bool) -> StmtValue {
        if value_discarded {
            StmtValue::None
        } else {
            self.emit_const(Value::Unit);
            StmtValue::Discard
        }
    }

    fn emit_jump(&mut self, kind: JumpKind) -> usize {
        let pos = self.chunk.code.len();
        // Conditional jumps pop their condition at runtime, so they carry
        // a -1 stack effect like every other pop. This MUST be accounted
        // here: `stack_height` assigns frame slot indices, and an
        // unaccounted pop shifts every later slot one too high — the
        // reader then loads a temp (silent corruption) or runs past the
        // frame top (LoadSlot OOB). `emit()` cannot be reused directly
        // because the target is patched in later.
        let (op, span, effect) = match kind {
            JumpKind::Always => (Op::Jump(0), Span::default(), 0),
            JumpKind::IfFalse => (Op::JumpIfFalse(0), Span::default(), -1),
            JumpKind::IfTrue => (Op::JumpIfTrue(0), Span::default(), -1),
            JumpKind::IfFalseBool(span) => (Op::JumpIfFalseBool(0, span), span, -1),
        };
        self.stack_height = self.stack_height.saturating_add_signed(effect);
        self.chunk.spans.push(span);
        self.chunk.code.push(op);
        pos
    }

    fn patch_jump(&mut self, pos: usize) {
        let target = self.chunk.code.len();
        let op = std::mem::replace(&mut self.chunk.code[pos], Op::Jump(0));
        self.chunk.code[pos] = match op {
            Op::Jump(_) => Op::Jump(target),
            Op::JumpIfFalse(_) => Op::JumpIfFalse(target),
            Op::JumpIfTrue(_) => Op::JumpIfTrue(target),
            Op::JumpIfFalseBool(_, span) => Op::JumpIfFalseBool(target, span),
            Op::ForNext {
                vars,
                body,
                in_env,
                span,
                ..
            } => Op::ForNext {
                vars,
                exit: target,
                body,
                in_env,
                span,
            },
            Op::WhileCond { span, .. } => Op::WhileCond { exit: target, span },
            Op::JumpIfFalseSlotCmpIntImm {
                a, imm, op, span, ..
            } => Op::JumpIfFalseSlotCmpIntImm {
                a,
                imm,
                op,
                target,
                span,
            },
            Op::JumpIfFalseSlotCmpIntSlot { a, b, op, span, .. } => Op::JumpIfFalseSlotCmpIntSlot {
                a,
                b,
                op,
                target,
                span,
            },
            other => {
                // Defensive: a non-jump op at the patch target. Restore it
                // and leave the jump unpatched rather than aborting.
                self.chunk.code[pos] = other;
                return;
            }
        };
    }

    /// Emit the loop test/back-edge (`ForNext`) at the current position
    /// and return its pc so the caller can patch the exit. `body` is the
    /// rotated loop's body entry.
    fn emit_for_next(&mut self, vars: Vec<String>, in_env: bool, body: usize, span: Span) -> usize {
        let pos = self.chunk.code.len();
        self.emit(Op::ForNext {
            vars,
            exit: 0,
            body,
            in_env,
            span,
        });
        pos
    }

    fn emit_while_cond(&mut self, span: Span) -> usize {
        let pos = self.chunk.code.len();
        self.emit(Op::WhileCond { exit: 0, span });
        pos
    }

    /// Chained-store temp: stash slot for the value under rewrite while the
    /// outer base/index evaluate (spec §7 left-to-right). Unutterable in
    /// source (NUL), so user code can neither name nor capture it; the
    /// temp scope keeps a nested chained store inside the base/index from
    /// clobbering an in-flight outer value.
    const WRITEBACK_TMP: &'static str = "\u{0}zz_wb";

    fn compile_write_back(&mut self, target: &Expr) {
        match target {
            Expr::Ident { name, span, .. } => match self.resolve(name) {
                Resolved::Slot(slot) => self.emit(Op::StoreSlot(slot as u16)),
                Resolved::Env => self.emit(Op::StoreVar(name.clone(), *span)),
                Resolved::State => self.emit(Op::StoreState(name.clone(), *span)),
            },
            Expr::Path { parts, span, .. } => self.compile_path_store(parts, *span),
            Expr::Field {
                obj, name, span, ..
            } => {
                // Take path: when `obj` is a direct home (Ident resolving to
                // a slot/env), the new value is already on the stack (obj
                // with the field set by the caller). Store it directly to
                // obj's home via `compile_write_back(obj)` — no `compile_expr`
                // clone of the container, no re-setting the field. Avoids the
                // O(n) deep copy of the container on every field write in
                // chained stores like `a.b.f = v`.
                if let Expr::Ident { name: obj_name, .. } = obj.as_ref() {
                    if self.move_home_of(obj_name).is_some() {
                        self.compile_write_back(obj);
                        return;
                    }
                }
                // Fallback: clone-based path (existing behavior).
                self.compile_expr(obj);
                // Type-driven fast path for set.
                if let Some(zz_checker::Type::Struct(struct_name, _)) = self.type_of(obj.span()) {
                    if let Some(sig) = self.structs.as_ref().and_then(|s| s.get(struct_name)) {
                        if let Some(idx) = sig.fields.iter().position(|(n, _)| n == name) {
                            self.emit(Op::SetFieldIdx(idx as u16, *span));
                            self.compile_write_back(obj);
                            return;
                        }
                    }
                }
                self.emit(Op::SetField(name.clone(), *span));
                self.compile_write_back(obj);
            }
            Expr::Index {
                obj, index, span, ..
            } => {
                // Chained index store (`m[0][0] = v`): the mutated inner
                // container sits on the stack; stash it so the outer
                // base/index evaluate BEFORE the value (spec §7
                // left-to-right), then store it back into its own home
                // and recurse so the write reaches the root binding.
                //
                // Take path: when the outer `obj` is a direct home (Ident
                // resolving to a slot/env) and the index is clean (no
                // assignment to `obj` inside it), take the home, store into
                // it in place (no clone), and restore — avoiding the O(n)
                // deep copy of the outer container on every inner write.
                // The take/restore window holds no user code (index is
                // compiled before the take), so it is sound for both slot
                // and env homes; env homes additionally reject calls in the
                // index, mirroring `try_emit_set_index_take`.
                let take_path = if let Expr::Ident { name, .. } = obj.as_ref() {
                    match self.move_home_of(name) {
                        Some(home) => {
                            let ok = self.move_window_clean(index, name)
                                && (matches!(home, TakeHome::Slot(_)) || !has_call(index));
                            if ok {
                                self.emit_take_index_writeback(home, index, *span);
                            }
                            ok
                        }
                        None => false,
                    }
                } else if let Expr::Path { parts, .. } = obj.as_ref() {
                    if parts.len() == 2 {
                        let key = format!("{}.{}", parts[0], parts[1]);
                        match self.move_home_of(&key) {
                            Some(home) => {
                                let ok = self.move_window_clean(index, &key)
                                    && (matches!(home, TakeHome::Slot(_)) || !has_call(index));
                                if ok {
                                    self.emit_take_index_writeback(home, index, *span);
                                }
                                ok
                            }
                            None => false,
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                if take_path {
                    return;
                }
                // Clone-based fallback: re-evaluate obj (may clone), store
                // into the clone, then write the clone back to the home.
                self.emit(Op::EnterScope);
                self.emit(Op::DefineVar(Self::WRITEBACK_TMP.to_string()));
                self.emit(Op::Pop);
                self.compile_expr(obj);
                self.compile_expr(index);
                self.emit(Op::LoadVar(Self::WRITEBACK_TMP.to_string(), *span));
                self.emit(Op::ExitScope);
                self.emit(Op::StoreIndexOp(*span));
                self.compile_write_back(obj);
            }
            _ => self.emit(Op::Pop),
        }
    }

    /// Compile a destructuring pattern. Expects the value to be on the stack.
    ///
    /// Every arm consumes exactly its own value, so elements are bound in
    /// order with the next element always on top (this also holds across
    /// nesting). All bindings go through the environment (`DefineVar` +
    /// `Pop`, the same sequence used for captured declarations): recording
    /// frame slots here is unsound because successive bindings would alias
    /// the same stack slot, assigning the first element to every variable.
    fn compile_destructure(&mut self, pat: &Pattern) {
        match pat {
            Pattern::Wildcard { .. } => {
                self.emit(Op::Pop);
            }
            Pattern::Binding { name, .. } => {
                self.emit(Op::DefineVar(name.name.clone()));
                self.emit(Op::Pop);
                self.locals.push(Local {
                    name: name.name.clone(),
                    slot: 0,
                    in_env: true,
                });
            }
            Pattern::Tuple { pats, .. } => {
                // Value is on stack. Unpack so the first element is on top,
                // then bind each element in order (each binding consumes
                // exactly its own element, net -1 per leaf).
                self.emit(Op::UnpackTuple(pats.len() as u8));
                for pat in pats {
                    self.compile_destructure(pat);
                }
            }
            Pattern::Literal { .. } | Pattern::Variant { .. } | Pattern::Or { .. } => {
                // These are match-only patterns, not valid in destructuring
                // (or-patterns in destructuring are rejected by the checker).
                self.emit(Op::Pop);
            }
        }
    }

    /// Compile one statement.
    ///
    /// `value_discarded` is `true` when the caller drops this statement's
    /// value (it emits `Op::Pop` for `StmtValue::Discard`): a value-producing
    /// statement can then skip bookkeeping nothing reads. See the
    /// `Stmt::For` arm.
    /// Compile one statement. R5: every path out of a batch region closes
    /// it; assert the depth is zero at every statement boundary.
    fn compile_stmt(&mut self, stmt: &Stmt, value_discarded: bool) -> StmtValue {
        let v = self.compile_stmt_inner(stmt, value_discarded);
        debug_assert_eq!(
            self.in_batch_depth, 0,
            "state batch region leaked out of statement"
        );
        debug_assert!(
            !self.pending_call_region,
            "call-cell region leaked out of statement"
        );
        v
    }

    fn compile_stmt_inner(&mut self, stmt: &Stmt, value_discarded: bool) -> StmtValue {
        match stmt {
            Stmt::Decl {
                name,
                ty,
                value,
                is_state,
                ..
            } => {
                // D1: `state` bindings live in the shared registry, not in
                // frame slots or the env chain. Register the name so loads/
                // stores emit `LoadState`/`StoreState`.
                if *is_state {
                    self.state_names.insert(name.name.clone());
                    self.compile_expr(value);
                } else {
                    // Fast path: empty flat array literal `arr: [int] = []`.
                    // Detect from the declaration annotation: the checker does
                    // not record `span_types` for empty array literals in
                    // annotated decls, so `type_of` returns `None` here and the
                    // literal would otherwise lower to a boxed `MakeArray(0)`
                    // while `arr[i]` reads emit `FlatGet`, a boxed/flat
                    // mismatch at runtime (flat_arrays.zz #74).
                    let is_flat_empty = matches!(
                        (ty, value),
                        (Some(ann), Expr::Array { elems, .. })
                            if elems.is_empty()
                                && matches!(
                                    &ann.kind,
                                    TyKind::Array(inner) if matches!(
                                        &inner.kind,
                                        TyKind::Int | TyKind::Float | TyKind::Bool
                                    )
                                )
                    );
                    if is_flat_empty {
                        let ann = ty.as_ref().unwrap();
                        let kind = match &ann.kind {
                            TyKind::Array(inner) => match &inner.kind {
                                TyKind::Int => FlatKind::Int,
                                TyKind::Float => FlatKind::Float,
                                TyKind::Bool => FlatKind::Bool,
                                _ => unreachable!(),
                            },
                            _ => unreachable!(),
                        };
                        self.emit_const(Value::Int(0));
                        self.emit(Op::MakeFlatArray {
                            kind,
                            span: value.span(),
                        });
                        // Record that this name holds a flat array at runtime,
                        // so `FlatGet`/`FlatLen` emission is safe for it.
                        self.flat_vars.insert(name.name.clone());
                    } else {
                        self.compile_expr(value);
                    }
                }
                if *is_state {
                    // `state name := expr` — store the initializer into the
                    // state registry. No slot allocation.
                    if self.is_main && self.scope_depth == 0 {
                        self.emit(Op::StoreState(name.name.clone(), value.span()));
                    }
                    // Non-module-level `state` is a compile error (caught by
                    // the checker); here we just store the value into a slot
                    // to keep the stack balanced.
                    StmtValue::None
                } else if self.is_main && self.scope_depth == 0 {
                    // Top-level: value goes into the reserved slot region.
                    if self.captured_at_top.contains(&name.name) {
                        self.emit(Op::DefineVar(name.name.clone()));
                        self.locals.push(Local {
                            name: name.name.clone(),
                            slot: 0,
                            in_env: true,
                        });
                        // DefineVar re-pushes the value; discard it.
                        StmtValue::Discard
                    } else {
                        let slot = self.promoted_slots[&name.name];
                        self.emit(Op::StoreSlot(slot as u16));
                        self.record_slot(slot, self.type_of(value.span()).cloned());
                        // Sync back to env at frame exit so later chunks
                        // (REPL statements, other modules) can read it.
                        self.chunk
                            .toplevel_slots
                            .push((name.name.clone(), slot as u16));
                        self.locals.push(Local {
                            name: name.name.clone(),
                            slot,
                            in_env: false,
                        });
                        // StoreSlot consumes the value; nothing left on the
                        // statement stack.
                        StmtValue::None
                    }
                } else if self.declare_local(&name.name) {
                    // Named local: the init value sits on top; record its
                    // resolved type for the IR locals table.
                    self.record_slot(self.stack_height - 1, self.type_of(value.span()).cloned());
                    StmtValue::Keep
                } else {
                    StmtValue::Discard
                }
            }
            Stmt::Import { .. } => StmtValue::None,
            // VM stub: extern C requires --native; calls fail at runtime with
            // a clear error (see vm/runtime.rs LoadVar/native dispatch).
            Stmt::ExternBlock { .. } | Stmt::Link { .. } => StmtValue::None,
            Stmt::Func {
                name, params, body, ..
            } => {
                let fname = name.join(".");
                let chunk = self.compile_func_body(&fname, body, params);
                self.emit(Op::MakeFunc {
                    name: fname,
                    params: params.clone(),
                    chunk,
                    defaults: Vec::new(),
                });
                StmtValue::Discard
            }
            Stmt::Return { value, .. } => {
                match value {
                    Some(e) => self.compile_expr(e),
                    None => self.emit_const(Value::Unit),
                }
                self.emit(Op::Return);
                StmtValue::None
            }
            Stmt::Struct { name, fields, .. } => {
                self.emit(Op::RegisterStruct {
                    name: name.join("."),
                    fields: fields.iter().map(|(n, _)| n.name.clone()).collect(),
                });
                StmtValue::Discard
            }
            // Aliases erase at check time: no ops to emit, so the statement
            // owns no value. `Discard` here would make the owning container
            // emit a `Pop` for a value that was never pushed, shifting every
            // later slot by one — `type A = int` followed by `x := 1` used to
            // panic in `StoreSlot`.
            Stmt::TypeAlias { .. } => StmtValue::None,
            // Traits erase at check time: their impl methods are ordinary
            // functions, reached through the runtime's method dispatch.
            Stmt::Trait { .. } => StmtValue::None,
            Stmt::Atomic { body, span, .. } => {
                // Compile the body as a sub-chunk. The VM executes it under
                // the state lock (see `Op::Atomic` in runtime.rs).
                let mut sub = Compiler::new();
                sub.type_scope = self.type_scope.clone();
                sub.symbol_map = self.symbol_map.clone();
                sub.top_globals = self.top_globals.clone();
                sub.state_names = self.state_names.clone();
                sub.types = self.types.clone();
                sub.resolutions = self.resolutions.clone();
                sub.structs = self.structs.clone();
                sub.native_names = self.native_names.clone();
                sub.func_info = self.func_info.clone();
                sub.enums = self.enums.clone();
                sub.impl_methods = self.impl_methods.clone();
                sub.in_atomic_depth = self.in_atomic_depth + 1;
                let mut last_stmt_value = StmtValue::None;
                for s in &body.stmts {
                    last_stmt_value = sub.compile_stmt(s, false);
                }
                // Discard any leftover value from the last statement.
                if matches!(last_stmt_value, StmtValue::Discard | StmtValue::Keep) {
                    sub.emit(Op::Pop);
                }
                self.emit(Op::Atomic {
                    body: Arc::new(sub.chunk),
                    span: *span,
                });
                // The atomic body chunk's return value is pushed onto the
                // stack by the frame return mechanism (line 821). Atomic
                // blocks yield no value, so discard it here.
                StmtValue::Discard
            }
            // Enums register their variant names so qualified
            // construction (`Token.IntLit(1)`) resolves at runtime.
            // Values are plain `Object`s — no other state needed.
            Stmt::Enum { name, variants, .. } => {
                self.emit(Op::RegisterEnum {
                    name: name.join("."),
                    variants: variants
                        .iter()
                        .map(|(n, p)| (n.name.clone(), p.is_some()))
                        .collect(),
                });
                StmtValue::Discard
            }
            Stmt::Impl { name, methods, .. } => {
                let type_name = name.join(".");
                for method in methods {
                    if let Stmt::Func {
                        name: mname,
                        generics: _,
                        params,
                        ret: _,
                        body,
                        ..
                    } = method
                    {
                        let full_name = format!("{}.{}", type_name, mname.join("."));
                        let chunk = self.compile_func_body(&full_name, body, params);
                        self.emit(Op::MakeFunc {
                            name: full_name,
                            params: params.clone(),
                            chunk,
                            defaults: Vec::new(),
                        });
                    }
                }
                StmtValue::Discard
            }
            Stmt::For {
                vars,
                iter,
                body,
                span,
                ..
            } => {
                let pre = self.stack_height;
                let num_vars_u8 = vars.len() as u8;
                self.emit_const(Value::Unit);
                self.compile_expr(iter);
                let setup_pos = self.chunk.code.len();
                self.emit(Op::ForSetup {
                    exit: 0,
                    header: 0,
                    span: *span,
                    num_vars: num_vars_u8,
                });
                // Rotated loop: enter at the test (emitted after the body),
                // so a non-exhausted `ForNext` jumps straight into the body.
                // That makes `ForNext` the back-edge as well as the test —
                // one dispatch per iteration instead of two — while
                // `continue` still targets it (the loop frame's header).
                let entry_pos = self.chunk.code.len();
                self.emit(Op::Jump(0));
                let body_start = self.chunk.code.len();
                // No standalone `Safepoint` here: the cooperative yield check
                // is charged to `ForNext` instead. `ForNext` runs once per
                // iteration and is the header target for both the back-edge
                // and `continue`, so the check still cannot be skipped — at
                // one dispatch less per iteration.
                // Determine if any var is captured by an inner closure
                let any_captured = vars.iter().any(|v| self.captured.contains(&v.name));
                let var_names: Vec<String> = vars.iter().map(|v| v.name.clone()).collect();
                // Push locals for each var — last var at highest slot,
                // first at lowest
                let num_vars = vars.len();
                // Declared loop-variable types for the IR locals table:
                // element types of the iterable (skipped for env-captured
                // vars, which bind in the environment, and for dynamics).
                let elem_tys = self
                    .type_of(iter.span())
                    .and_then(|t| Self::iter_elems(t, num_vars));
                for (i, v) in vars.iter().enumerate().rev() {
                    let in_env = self.captured.contains(&v.name);
                    if !in_env {
                        if let Some(tys) = elem_tys.as_ref().and_then(|e| e.get(i).cloned()) {
                            self.record_slot(self.stack_height - num_vars + i, Some(tys));
                        }
                    }
                    self.locals.push(Local {
                        name: v.name.clone(),
                        slot: self.stack_height - num_vars + i,
                        in_env,
                    });
                }
                // Loop-var slots for the IR vartab, in var order
                // (`u16::MAX` = env-captured, no slot): lets AOT peels
                // address the pushed values without re-deriving positions.
                // Pushed after the `ForNext` is emitted (below): vartab
                // entries pair with `ForNext` ops in chunk order, and a
                // nested loop in the body emits its op first.
                let vartab_slots: Vec<u16> = (0..num_vars)
                    .map(|i| {
                        let v = &vars[i];
                        if self.captured.contains(&v.name) {
                            u16::MAX
                        } else {
                            (self.stack_height - num_vars + i) as u16
                        }
                    })
                    .collect();
                let body_needs_env = self.scope_declares_captured(body);
                // The loop's result slot is written before `ForSetup` and only
                // read by a caller that keeps the loop's value. When the caller
                // drops it, nothing reads it — and then nothing reads the
                // body's own trailing value either, so the body is told that
                // up front (see `compile_block_body`'s `trailing_value_dead`).
                let dead_result = value_discarded && !body_needs_env;
                if body_needs_env {
                    self.emit(Op::EnterScope);
                }
                self.scope_depth += 1;
                let body_tail = self.compile_block_body(body, true, dead_result);
                self.scope_depth -= 1;
                if body_needs_env {
                    self.emit(Op::ExitScope);
                }
                if !dead_result {
                    if body_tail.needs_result_unit {
                        // Trailing slot declaration (see `compile_block_body`):
                        // supply the loop-result value `SetLoopResult` pops.
                        self.emit_const(Value::Unit);
                    }
                    self.emit(Op::SetLoopResult);
                }
                // A dead-result body leaves nothing behind (see
                // `compile_block_body`), so there is no tail value to settle.
                // Either way the loop's own slot keeps the `Unit` placeholder
                // written before `ForSetup`, which the caller's `Op::Pop`
                // removes.
                // Test + back-edge last (rotated layout): `patch_jump` fills
                // the exit, then the entry jump and the setup header point at
                // it.
                let header = self.emit_for_next(var_names, any_captured, body_start, *span);
                self.patch_jump(header);
                let exit = self.chunk.code.len();
                self.chunk.fornext_slots.push(vartab_slots);
                self.chunk.code[entry_pos] = Op::Jump(header);
                self.chunk.code[setup_pos] = Op::ForSetup {
                    exit,
                    header,
                    span: *span,
                    num_vars: num_vars_u8,
                };
                // Pop locals
                for _ in vars {
                    self.locals.pop();
                }
                self.stack_height = pre + 1;
                StmtValue::Discard
            }
            Stmt::Break { span, .. } => {
                self.emit(Op::Break(*span));
                StmtValue::None
            }
            Stmt::Continue { span, .. } => {
                self.emit(Op::Continue(*span));
                StmtValue::None
            }
            Stmt::Defer { expr, .. } => {
                let body = Block {
                    stmts: vec![Stmt::Expr(expr.as_ref().clone())],
                    span: expr.span(),
                    node_id: NodeId::default(),
                };
                let scope = self.type_scope.clone();
                let chunk = self.compile_func_body(&scope, &body, &[]);
                self.emit(Op::MakeClosure {
                    params: vec![],
                    chunk,
                    defaults: Vec::new(),
                });
                self.emit(Op::DeferRecord);
                StmtValue::None
            }
            Stmt::Destructure { pat, value, .. } => {
                self.compile_expr(value);
                self.compile_destructure(pat);
                StmtValue::None
            }
            Stmt::Assign { target, value, .. } => match target {
                // `_ = expr` — evaluate `expr` for effect, drop the value.
                // There is no storage for `_`, so just compile the RHS and
                // let the caller discard the result.
                Expr::Ident { name, .. } if name == "_" => {
                    self.compile_expr(value);
                    StmtValue::Discard
                }
                Expr::Ident { name, span, .. } => {
                    // Fast path: `x = x + y` / `x = x + 1` / `x = x + N` with
                    // operands resolving to local slots -> single fused op.
                    // Nested left spines (`x = (x + y) % 7`) fuse into a short
                    // chain that reuses the target slot as scratch.
                    if let Some(ops) = self.try_slot_binop_chain(name, value) {
                        for op in ops {
                            self.emit(op);
                        }
                        self.stmt_unit(value_discarded)
                    } else if let Some(op) = self.try_slot_binop(name, value) {
                        self.emit(op);
                        self.stmt_unit(value_discarded)
                    } else if self.try_emit_move_push_ident(name, *span, value)
                        || self.try_emit_move_insert(name, name, *span, value)
                        || self.try_emit_str_concat_take(name, value, *span)
                        || self.try_emit_str_prepend_take(name, value, *span)
                    {
                        self.stmt_unit(value_discarded)
                    } else if let Resolved::Slot(dst_slot) = self.resolve(name) {
                        // `x = s.f` -> GetFieldSlotIdx: copy field straight
                        // into dst slot, no container clone, no stack traffic.
                        if let Expr::Field {
                            obj, name: field, ..
                        } = value
                        {
                            if let Some(op) =
                                self.try_emit_get_field_slot_idx(obj, field, dst_slot as u16, *span)
                            {
                                self.emit(op);
                                return self.stmt_unit(value_discarded);
                            }
                        }
                        // `x = arr[i]` -> IndexIntSlot: single bounds check,
                        // no tag loop.
                        if let Expr::Index { obj, index, .. } = value {
                            if let Some(op) =
                                self.try_emit_index_int_slot(obj, index, dst_slot as u16, *span)
                            {
                                self.emit(op);
                                return self.stmt_unit(value_discarded);
                            }
                            // `x = dict[key]` -> IndexDictInt: int-keyed dict
                            // fast path.
                            if let Some(op) =
                                self.try_emit_index_dict_int(obj, index, dst_slot as u16, *span)
                            {
                                self.emit(op);
                                return self.stmt_unit(value_discarded);
                            }
                        }
                        // Fall through to generic store below.
                        self.compile_expr(value);
                        self.move_take = None;
                        self.emit(Op::StoreSlot(dst_slot as u16));
                        self.stmt_unit(value_discarded)
                    } else {
                        // `s = s + rhs` take: take `s` from its home, append
                        // `rhs` in place, restore. Works for both Slot and
                        // Env homes (Slot case handled above; this is the
                        // Env/State fallback).
                        if self.try_emit_str_concat_take(name, value, *span)
                            || self.try_emit_str_prepend_take(name, value, *span)
                        {
                            self.stmt_unit(value_discarded)
                        } else {
                            // Move-take for `x = f(x, ...)`: the flag makes the
                            // single `x` load take; cleared after the RHS either
                            // way (unfired means some exotic path skipped the
                            // load — the generic clone stands in).
                            if let Some(home) = self.thread_take_home(name, value) {
                                self.move_take = Some((name.clone(), home));
                            }
                            self.compile_expr(value);
                            self.move_take = None;
                            match self.resolve(name) {
                                Resolved::Slot(slot) => self.emit(Op::StoreSlot(slot as u16)),
                                Resolved::Env => self.emit(Op::StoreVar(name.clone(), *span)),
                                Resolved::State => self.emit(Op::StoreState(name.clone(), *span)),
                            }
                            self.stmt_unit(value_discarded)
                        }
                    }
                }
                Expr::Path { parts, span, .. } => {
                    let full = parts.join(".");
                    // Move-take: fused push/field takes (locals and
                    // module-global homes). State bindings live in the
                    // registry, not slots, so they cannot use move-path
                    // optimization; fall through to StoreState.
                    if parts.len() == 2
                        && !self.state_names.contains(&full)
                        && self.try_emit_move_path(parts, *span, value)
                    {
                        return self.stmt_unit(value_discarded);
                    }
                    // Move-take for `ns.x = f(ns.x, ...)`: thread the
                    // global through the call instead of cloning it
                    // (slot homes only; the flag is consumed by the
                    // single matching path load, cleared either way).
                    if parts.len() == 2 && self.thread_classify_path(parts, value, *span).is_some()
                    {
                        if let Some((flag_key, home)) = self.thread_take_home_path(parts) {
                            self.move_take = Some((flag_key, home));
                            self.compile_expr(value);
                            self.move_take = None;
                            self.compile_path_store(parts, *span);
                            return self.stmt_unit(value_discarded);
                        }
                    }
                    let full = parts.join(".");
                    // `bare.e = vec.insert(bare.e, i, v)` / `bare.e = bare.e.insert(i, v)` —
                    // module-qualified insert take fusion for top-level variables.
                    if parts.len() == 2 {
                        let var = &parts[1];
                        if self.try_emit_move_insert(var, &full, *span, value) {
                            return self.stmt_unit(value_discarded);
                        }
                    }
                    // Take-restore field stores (#242): pure stores and
                    // self-read-modify-write skip the container clone.
                    // Module-namespace targets fall through (their heads
                    // never resolve to a takeable home).
                    if parts.len() == 2
                        && (self.try_emit_field_binop_take(&parts[0], &parts[1], value, *span)
                            || self.try_emit_set_field_take(&parts[0], &parts[1], value, *span))
                    {
                        return self.stmt_unit(value_discarded);
                    }
                    // Namespaced top-level slot promotion: `ns.sum = ns.sum + i`
                    // resolves to a direct slot when the full name is a local.
                    if let Resolved::Slot(_) = self.resolve(&full) {
                        if let Some(op) = self.try_slot_binop_path(parts, value) {
                            self.emit(op);
                            return self.stmt_unit(value_discarded);
                        }
                    }
                    self.compile_expr(value);
                    self.compile_path_store(parts, *span);
                    self.stmt_unit(value_discarded)
                }
                Expr::Index {
                    obj, index, span, ..
                } => {
                    // Take-restore plain index stores (`a[i] = v`): keeps
                    // the container uniquely owned so the element write
                    // mutates in place instead of deep-copying it.
                    if self.try_emit_set_index_take(obj, index, value, *span, None) {
                        return self.stmt_unit(value_discarded);
                    }
                    // Take-restore indexed field stores (#242): `s.f[i]`
                    // and path-spelled equivalents.
                    let home_field: Option<(&str, &str)> = match obj.as_ref() {
                        Expr::Field {
                            obj: inner,
                            name: f,
                            ..
                        } => Self::field_home_obj(inner).map(|h| (h, f.as_str())),
                        Expr::Path { parts, .. } if parts.len() == 2 => {
                            Some((parts[0].as_str(), parts[1].as_str()))
                        }
                        _ => None,
                    };
                    if let Some((home, field)) = home_field {
                        if self.try_emit_set_field_index_take(home, field, index, value, *span) {
                            return self.stmt_unit(value_discarded);
                        }
                    }
                    // Source order: base, index, value (spec §7). The
                    // stack layout stays [base, index, value] for the new
                    // StoreIndexOp pop order (value, index, object).
                    self.compile_expr(obj);
                    self.compile_expr(index);
                    self.compile_expr(value);
                    self.emit(Op::StoreIndexOp(*span));
                    self.compile_write_back(obj);
                    self.stmt_unit(value_discarded)
                }
                Expr::Field {
                    obj, name, span, ..
                } => {
                    // Move-take for simple field homes (`s.f = ...`).
                    if let Expr::Ident { name: obj_name, .. } = obj.as_ref() {
                        let target = Expr::Path {
                            parts: vec![obj_name.clone(), name.clone()],
                            span: *span,
                            node_id: NodeId::default(),
                        };
                        let nv = self.normalize_move_value(value);
                        let v2 = nv.as_ref().unwrap_or(value);
                        if let Some(MoveKind::FieldPush { obj: o, field: f }) =
                            classify_self_assign(&target, v2)
                        {
                            // Receiver must spell the target exactly (a
                            // differently-spelled occurrence names another
                            // variable, e.g. a shadowing twin).
                            let receiver_ok = match value {
                                Expr::Call { args, .. } => {
                                    args.first().is_some_and(|r| {
                                        matches!(r, Expr::Field { obj: ro, name: rn, .. }
                                            if rn == &f && matches!(ro.as_ref(), Expr::Ident { name: on, .. } if on == &o))
                                    })
                                }
                                _ => false,
                            };
                            if o == *obj_name
                                && f == *name
                                && receiver_ok
                                && self.try_emit_move_field(&o, &f, value, *span)
                            {
                                return self.stmt_unit(value_discarded);
                            }
                        }
                    }
                    // Take-restore field stores (#242): pure stores and
                    // self-read-modify-write skip the container clone.
                    if let Expr::Ident { name: obj_name, .. } = obj.as_ref() {
                        if self.try_emit_field_binop_take(obj_name, name, value, *span)
                            || self.try_emit_set_field_take(obj_name, name, value, *span)
                        {
                            return self.stmt_unit(value_discarded);
                        }
                    }
                    // Source order: base, then value (spec §7). `Swap`
                    // feeds the value-below `SetField` layout.
                    self.compile_expr(obj);
                    self.compile_expr(value);
                    self.emit(Op::Swap);
                    // Type-driven fast path for field assignment.
                    if let Some(zz_checker::Type::Struct(struct_name, _)) = self.type_of(obj.span())
                    {
                        if let Some(sig) = self.structs.as_ref().and_then(|s| s.get(struct_name)) {
                            if let Some(idx) = sig.fields.iter().position(|(n, _)| n == name) {
                                self.emit(Op::SetFieldIdx(idx as u16, *span));
                                self.compile_write_back(obj);
                                return self.stmt_unit(value_discarded);
                            }
                        }
                    }
                    self.emit(Op::SetField(name.clone(), *span));
                    self.compile_write_back(obj);
                    self.stmt_unit(value_discarded)
                }
                _ => {
                    // Defensive: an assignment target that cannot be stored
                    // to. Leave the stack untouched rather than aborting.
                    StmtValue::None
                }
            },
            Stmt::CompoundAssign {
                target,
                op,
                value,
                span,
                ..
            } => match target {
                Expr::Ident { name, .. } if self.state_names.contains(name) => {
                    // D2: `state x OP= v` is a single atomic RMW under one
                    // lock acquisition. Emit `RmwState` directly instead of
                    // rewriting to `Assign` (which would be separate
                    // LoadState + StoreState — not atomic).
                    self.compile_expr(value);
                    self.emit(Op::RmwState(name.clone(), *op, *span));
                    StmtValue::None
                }
                Expr::Path {
                    parts, span: pspan, ..
                } => {
                    let full = parts.join(".");
                    if self.state_names.contains(&full) {
                        self.compile_expr(value);
                        self.emit(Op::RmwState(parts.join("."), *op, *pspan));
                        StmtValue::None
                    } else {
                        // Fall through to generic path
                        let synthetic = Stmt::Assign {
                            target: target.clone(),
                            value: Expr::Binary {
                                op: *op,
                                left: Box::new(target.clone()),
                                right: Box::new(value.clone()),
                                span: *span,
                                node_id: NodeId::default(),
                            },
                            span: *span,
                            node_id: NodeId::default(),
                        };
                        self.compile_stmt(&synthetic, value_discarded)
                    }
                }
                Expr::Ident { .. } => {
                    // Side-effect-free receivers: rewrite to the plain
                    // Assign path with a synthesized
                    // `target = target OP value`, so slot fusion, green
                    // handling, and struct paths behave identically.
                    // (Re-evaluating an Ident/Path is unobservable.)
                    //
                    // The fused fast paths key off the Binary node's
                    // span in the checker's type table, which has no
                    // entry for a synthesized node. Seed it with the
                    // target's own type: the checker already unified
                    // `target OP value` with the target, so this is
                    // exactly what `x = x OP y` would have recorded.
                    // Without it, `x += 1` falls off the SlotInc fast
                    // path and runs ~25% slower than `x = x + 1`.
                    if let Some(ty) = self.type_of(target.span()).cloned() {
                        // `types` is shared (`Arc`); `make_mut` clones
                        // only if another owner exists, otherwise edits
                        // in place — either way our synthetic entry never
                        // leaks into anyone else's table.
                        if let Some(types) = self.types.as_mut() {
                            let table = std::sync::Arc::make_mut(types);
                            table.insert(
                                zz_checker::SpanKey::new(
                                    zz_arena::Symbol(
                                        *self
                                            .symbol_map
                                            .get(&self.type_scope)
                                            .expect("type_scope should be in symbol_map"),
                                    ),
                                    *span,
                                ),
                                ty,
                            );
                        }
                    }
                    let synthetic = Stmt::Assign {
                        target: target.clone(),
                        value: Expr::Binary {
                            op: *op,
                            left: Box::new(target.clone()),
                            right: Box::new(value.clone()),
                            span: *span,
                            node_id: NodeId::default(),
                        },
                        span: *span,
                        node_id: NodeId::default(),
                    };
                    self.compile_stmt(&synthetic, value_discarded)
                }
                Expr::Index { obj, index, .. } => {
                    // Take-restore compound index stores (`a[i] += v`): same
                    // win as the plain store, and the sharper case in
                    // practice (counting loops). The rhs is evaluated before
                    // the take, so `a[i] += a[j]` still stays generic.
                    if self.try_emit_set_index_take(obj, index, value, *span, Some(*op)) {
                        return self.stmt_unit(value_discarded);
                    }
                    // Receiver first (same order as the tree-walker),
                    // each evaluated exactly once.
                    self.compile_expr(obj);
                    self.compile_expr(index);
                    self.compile_expr(value);
                    self.emit(Op::CompoundIndexOp {
                        op: *op,
                        span: *span,
                    });
                    self.compile_write_back(obj);
                    self.stmt_unit(value_discarded)
                }
                Expr::Field { obj, name, .. } => {
                    self.compile_expr(obj);
                    self.compile_expr(value);
                    self.emit(Op::CompoundFieldOp {
                        name: name.clone(),
                        op: *op,
                        span: *span,
                    });
                    self.compile_write_back(obj);
                    self.stmt_unit(value_discarded)
                }
                _ => {
                    // Defensive: a compound-assignment target that cannot be
                    // stored to. Leave the stack untouched rather than aborting.
                    StmtValue::None
                }
            },
            Stmt::Expr(e) => {
                // A discarded `if` needs no value: compile it as a statement,
                // which drops the missing-else arm's `const unit`, the `jmp`
                // over it and the caller's `Pop` — three ops out of every
                // statement-position `if` in a loop body. Only when the value
                // is dead; a trailing `if` whose value is read keeps the
                // value-producing shape.
                if value_discarded {
                    if let Expr::If {
                        cond,
                        then,
                        els,
                        span,
                        ..
                    } = e
                    {
                        self.compile_if_stmt(cond, then, els, *span);
                        return StmtValue::None;
                    }
                    // A discarded `while` needs no loop-result value: the
                    // per-iteration `SetLoopResult` and the unit it popped
                    // only ever fed a caller that read the value.
                    if let Expr::While {
                        cond, body, span, ..
                    } = e
                    {
                        self.compile_while(cond, body, *span, true);
                        return StmtValue::None;
                    }
                }
                // Move-take: fused `x.push(e)` / `x.append(e)` /
                // `append(x, e)` statements (take, push reusing the owned
                // `Vec`, store back — the existing write-back below stays
                // for every other method).
                if self.try_emit_move_push_stmt(e) {
                    return StmtValue::None;
                }
                // Bare-statement free-form push: `vec.push(v, x)` /
                // `std.vec.push(v, x)` as a discarded statement mutates `v`
                // in place, matching the method form `v.push(x)` and AOT's
                // void-context `zz_vec_push_take` path. Only when the result
                // is discarded and `v` resolves to a direct local/global
                // home; expression context (`c = vec.push(v, x)`) keeps the
                // generic immutable native call (returns a new array, leaves
                // `v` untouched).
                if value_discarded {
                    if let Expr::Call {
                        callee,
                        args,
                        named,
                        ..
                    } = e
                    {
                        if named.is_empty() && args.len() == 2 {
                            let callee = callee.as_ref();
                            // Only the canonical `vec.push` / `std.vec.push`
                            // spellings qualify: any other std-native Ident
                            // callee (e.g. `assert_eq(x, 42)`) must stay a
                            // generic call, otherwise a 2-arg native whose
                            // first arg is a variable would be misfused into
                            // an in-place push of that variable.
                            let spelling: Option<String> = match callee {
                                Expr::Ident { name, .. } => {
                                    if matches!(name.as_str(), "vec.push" | "std.vec.push") {
                                        Some(name.clone())
                                    } else {
                                        None
                                    }
                                }
                                Expr::Path { parts, .. } => {
                                    let joined = parts.join(".");
                                    if joined == "vec.push" || joined == "std.vec.push" {
                                        Some(joined)
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            };
                            if let Some(spelling) = spelling {
                                // Only the real stdlib native — never a user
                                // shadow or local.
                                let is_std_push = !self.func_info.contains_key(&spelling)
                                    && self
                                        .native_names
                                        .as_ref()
                                        .is_some_and(|n| zz_checker::contains_std(n, &spelling));
                                if is_std_push {
                                    let home = match &args[0] {
                                        Expr::Ident { name, .. } => match self.resolve(name) {
                                            Resolved::Slot(slot) => {
                                                Some(TakeHome::Slot(slot as u16))
                                            }
                                            Resolved::Env => Some(TakeHome::Env(name.clone())),
                                            Resolved::State => None,
                                        },
                                        _ => None,
                                    };
                                    if let Some(home) = home {
                                        self.compile_expr(&args[1]);
                                        self.emit(Op::VecPush {
                                            home,
                                            span: e.span(),
                                        });
                                        return StmtValue::None;
                                    }
                                }
                            }
                        }
                    }
                }
                // Method call write-back: if `obj.method(args)` is called as a
                // statement, the return value (e.g. the new array from push/pop)
                // must be written back to `obj` so the mutation is visible.
                // Only intercept known mutating methods to avoid corrupting
                // non-mutating calls (e.g. `arr.len()` should not write back).
                if let Expr::Call {
                    callee,
                    args,
                    named,
                    ..
                } = e
                {
                    // Known mutating array methods that return the modified array.
                    const MUTATING_METHODS: &[&str] =
                        &["push", "pop", "insert", "remove", "reverse", "sort"];

                    // Handle `arr.push(x)` — parsed as Path { parts: ["arr", "push"] }
                    if let Expr::Path { parts, .. } = callee.as_ref() {
                        if parts.len() == 2 {
                            let method_name = &parts[1];
                            // A dotted stdlib native (`fs.append`,
                            // `fs.remove`, …) is a real call, not an
                            // array-method write-back. The typed pipeline
                            // knows every native name; without it the
                            // rewrite would emit LoadVar(fs) for a module
                            // namespace ("undefined variable `fs`").
                            let dotted = parts.join(".");
                            let is_native = self
                                .native_names
                                .as_ref()
                                .is_some_and(|n| zz_checker::contains_std(n, &dotted));
                            if !is_native && MUTATING_METHODS.contains(&method_name.as_str()) {
                                let obj_name = &parts[0];
                                // Compile: LoadVar(obj) + args + CallMethod(method)
                                match self.resolve(obj_name) {
                                    Resolved::Slot(slot) => self.emit(Op::LoadSlot(slot as u16)),
                                    Resolved::Env => {
                                        self.emit(Op::LoadVar(obj_name.clone(), e.span()))
                                    }
                                    Resolved::State => {
                                        self.emit(Op::LoadState(obj_name.clone(), e.span()))
                                    }
                                }
                                for a in args {
                                    self.compile_expr(a);
                                }
                                for (_, val) in named {
                                    self.compile_expr(val);
                                }
                                self.emit(Op::CallMethod {
                                    name: method_name.clone(),
                                    argc: (args.len() + named.len()) as u16,
                                    span: e.span(),
                                    recv_home: None,
                                });
                                // Write back: StoreVar(obj) pops the result into the variable
                                match self.resolve(obj_name) {
                                    Resolved::Slot(slot) => self.emit(Op::StoreSlot(slot as u16)),
                                    Resolved::Env => {
                                        self.emit(Op::StoreVar(obj_name.clone(), e.span()))
                                    }
                                    Resolved::State => {
                                        self.emit(Op::StoreState(obj_name.clone(), e.span()))
                                    }
                                }
                                return StmtValue::None;
                            }
                        }
                    }
                    // Chained receiver (`base.field.push(x)`, deeper chains
                    // alike): method is the last segment; call on the chain
                    // value, then store back through the chain (any depth).
                    // Without this the result was discarded — a silent no-op
                    // that diverged from the assign form (`b.cmds = ...`).
                    if let Expr::Path { parts, .. } = callee.as_ref() {
                        if parts.len() >= 3 {
                            let method_name = parts.last().unwrap();
                            let dotted = parts.join(".");
                            let is_native = self
                                .native_names
                                .as_ref()
                                .is_some_and(|n| zz_checker::contains_std(n, &dotted));
                            if !is_native && MUTATING_METHODS.contains(&method_name.as_str()) {
                                let recv_parts = parts[..parts.len() - 1].to_vec();
                                self.compile_path_load(&recv_parts, e.span(), NodeId::default());
                                for a in args {
                                    self.compile_expr(a);
                                }
                                for (_, val) in named {
                                    self.compile_expr(val);
                                }
                                self.emit(Op::CallMethod {
                                    name: method_name.clone(),
                                    argc: (args.len() + named.len()) as u16,
                                    span: e.span(),
                                    recv_home: None,
                                });
                                self.compile_path_store(&recv_parts, e.span());
                                return StmtValue::None;
                            }
                        }
                    }
                    // Handle `vec.push(arr, x)` / `std.vec.push(arr, x)`
                    // as a bare statement: the result (new array) must be
                    // written back to `arr` so the mutation is visible.
                    // Mirrors the AOT void-context flat-push fast path and
                    // the tree-walker write-back. `vec.push`/`std.vec.push`
                    // are stdlib natives, so they bypass the method write-back
                    // guard above (which skips stdlib natives).
                    if let Expr::Path { parts, .. } = callee.as_ref() {
                        let is_vec_push =
                            (parts.len() == 2 && parts[0] == "vec" && parts[1] == "push")
                                || (parts.len() == 3
                                    && parts[0] == "std"
                                    && parts[1] == "vec"
                                    && parts[2] == "push");
                        if is_vec_push && args.len() == 2 && named.is_empty() {
                            if let Expr::Ident { name: arr_name, .. } = &args[0] {
                                let is_native = self
                                    .native_names
                                    .as_ref()
                                    .is_some_and(|n| zz_checker::contains_std(n, &parts.join(".")));
                                if is_native {
                                    match self.resolve(arr_name) {
                                        Resolved::Slot(slot) => {
                                            self.emit(Op::LoadSlot(slot as u16));
                                        }
                                        Resolved::Env => {
                                            self.emit(Op::LoadVar(arr_name.clone(), e.span()));
                                        }
                                        Resolved::State => {
                                            self.emit(Op::LoadState(arr_name.clone(), e.span()));
                                        }
                                    }
                                    self.compile_expr(&args[1]);
                                    self.emit(Op::CallNative {
                                        name: "vec.push".to_string(),
                                        argc: 2,
                                        span: e.span(),
                                    });
                                    match self.resolve(arr_name) {
                                        Resolved::Slot(slot) => {
                                            self.emit(Op::StoreSlot(slot as u16));
                                        }
                                        Resolved::Env => {
                                            self.emit(Op::StoreVar(arr_name.clone(), e.span()));
                                        }
                                        Resolved::State => {
                                            self.emit(Op::StoreState(arr_name.clone(), e.span()));
                                        }
                                    }
                                    return StmtValue::None;
                                }
                            }
                        }
                    }
                    // Handle `obj.method(x)` — parsed as Field { obj, name }
                    if let Expr::Field {
                        obj: field_obj,
                        name: method_name,
                        ..
                    } = callee.as_ref()
                    {
                        if MUTATING_METHODS.contains(&method_name.as_str()) {
                            if let Expr::Ident { name, span, .. } = field_obj.as_ref() {
                                self.compile_expr(field_obj);
                                for a in args {
                                    self.compile_expr(a);
                                }
                                for (_, val) in named {
                                    self.compile_expr(val);
                                }
                                self.emit(Op::CallMethod {
                                    name: method_name.clone(),
                                    argc: (args.len() + named.len()) as u16,
                                    span: e.span(),
                                    recv_home: None,
                                });
                                match self.resolve(name) {
                                    Resolved::Slot(slot) => self.emit(Op::StoreSlot(slot as u16)),
                                    Resolved::Env => self.emit(Op::StoreVar(name.clone(), *span)),
                                    Resolved::State => {
                                        self.emit(Op::StoreState(name.clone(), *span))
                                    }
                                }
                                return StmtValue::None;
                            }
                        }
                    }
                }
                // NOTE: the bare `append(arr, val)` builtin was removed — push
                // is `vec.push(x, e)` or the method `x.push(e)`.
                self.compile_expr(e);
                StmtValue::Discard
            }
        }
    }

    fn compile_block(&mut self, block: &Block) {
        let needs_env = self.scope_declares_captured(block);
        if needs_env {
            self.emit(Op::EnterScope);
        }
        self.scope_depth += 1;
        self.compile_block_body(block, false, false);
        self.scope_depth -= 1;
        if needs_env {
            self.emit(Op::ExitScope);
        }
    }

    /// Compile a block whose value nobody reads (statement position): the
    /// trailing statement is told its value is unused, so it does not push
    /// one, and a trailing slot declaration — whose value doubles as the
    /// block's result and is left behind by `PopN(n - 1)` — is dropped here
    /// instead of by a caller that does not exist.
    fn compile_block_stmt(&mut self, block: &Block) {
        let needs_env = self.scope_declares_captured(block);
        if needs_env {
            self.emit(Op::EnterScope);
        }
        self.scope_depth += 1;
        let _ = self.compile_block_body(block, false, true);
        self.scope_depth -= 1;
        if needs_env {
            self.emit(Op::ExitScope);
        }
    }

    /// Statement-position `if`: no arm produces a value, so there is no
    /// `const unit` in the missing-else arm, no `jmp` over it, and no `Pop`
    /// at the caller. Every path leaves the stack where it started — `jfb`
    /// pops the condition, each arm is compiled with its trailing value dead.
    fn compile_if_stmt(&mut self, cond: &Expr, then: &Block, els: &Option<Box<Expr>>, span: Span) {
        let pre = self.stack_height;
        let j = self.emit_cond_jump(cond, span);
        self.compile_block_stmt(then);
        match els.as_deref() {
            // `else if` chains recurse so no arm materializes a value.
            Some(Expr::If {
                cond,
                then,
                els,
                span,
                ..
            }) => {
                let j2 = self.emit_jump(JumpKind::Always);
                self.patch_jump(j);
                self.compile_if_stmt(cond, then, els, *span);
                self.patch_jump(j2);
            }
            Some(Expr::Block(b)) => {
                let j2 = self.emit_jump(JumpKind::Always);
                self.patch_jump(j);
                self.compile_block_stmt(b);
                self.patch_jump(j2);
            }
            Some(other) => {
                let j2 = self.emit_jump(JumpKind::Always);
                self.patch_jump(j);
                self.compile_expr(other);
                self.emit(Op::Pop);
                self.patch_jump(j2);
            }
            None => self.patch_jump(j),
        }
        debug_assert_eq!(self.stack_height, pre);
    }

    /// Compile a `while` loop.
    ///
    /// `dead` means the loop's value is discarded (statement position): then
    /// no `SetLoopResult` runs per iteration, the body is told its trailing
    /// value is dead, and the result placeholder — the slot the runtime's
    /// `stack_base + 1` truncation keeps — is dropped once on exit.
    ///
    /// The cooperative yield check lives in `WhileCond` rather than a
    /// standalone `Safepoint`: the op is reached once per test (entry,
    /// back-edge and `continue` all land on the condition), so the check
    /// cannot be skipped, at one dispatch less per iteration.
    fn compile_while(&mut self, cond: &Expr, body: &Block, span: Span, dead: bool) {
        let pre = self.stack_height;
        let setup_pos = self.chunk.code.len();
        self.emit(Op::WhileSetup { exit: 0, header: 0 });
        self.emit_const(Value::Unit);
        let header = self.chunk.code.len();
        // Fast path: `a < b` / `a < N` on local slots -> single fused
        // comparison op instead of LoadSlot/LoadSlot/BinOp.
        if let Some(op) = self.try_slot_compare(cond) {
            self.emit(op);
        } else {
            self.compile_expr(cond);
        }
        let j = self.emit_while_cond(span);
        let body_needs_env = self.scope_declares_captured(body);
        if body_needs_env {
            self.emit(Op::EnterScope);
        }
        self.scope_depth += 1;
        // Same shape as the `for` arm: an env-captured body keeps the
        // value-producing path (its trailing `DefineVar` is the result).
        let dead_result = dead && !body_needs_env;
        let body_tail = self.compile_block_body(body, true, dead_result);
        self.scope_depth -= 1;
        if body_needs_env {
            self.emit(Op::ExitScope);
        }
        if !dead_result {
            if body_tail.needs_result_unit {
                // Trailing slot declaration (see `compile_block_body`):
                // supply the loop-result value `SetLoopResult` pops.
                self.emit_const(Value::Unit);
            }
            self.emit(Op::SetLoopResult);
        }
        // Dead bodies (`dead_result`) leave nothing behind: their cleanup
        // dropped every local and any trailing value, so there is nothing
        // to pop before the back-edge (and nothing to store as a result).
        self.emit(Op::Jump(header));
        // Exit label: `break` and the falsy test both land here. In the dead
        // form it starts with the `Pop` that drops the result placeholder,
        // so neither path can leave it behind. Patched before that `Pop` is
        // emitted so the label is its own position, not the next op's.
        let exit = self.chunk.code.len();
        self.patch_jump(j);
        if dead {
            self.emit(Op::Pop);
        }
        self.chunk.code[setup_pos] = Op::WhileSetup { exit, header };
        self.stack_height = pre + usize::from(!dead);
    }
    /// Compile a block body, cleaning up its locals.
    ///
    /// `is_loop_body`: loop bodies sit above live loop-var slots, so their
    /// cleanup keeps the full `PopN(n)` count (the result lands in the top
    /// var slot — the `SetLoopResult` dance below). Plain blocks with a
    /// trailing slot declaration instead hold only n values (the result IS
    /// the last local) and need `PopN(n - 1)`.
    ///
    /// `trailing_value_dead`: nothing reads this body's value — not even the
    /// caller (a `for` whose own value is discarded, a statement-position
    /// block, a named function body that returns through `return`). The
    /// trailing statement is then compiled knowing its value is dead, and the
    /// cleanup leaves **no** result on the stack, so the caller owes no settle
    /// `Pop` and a statement-shaped tail stays a pure statement (`if`, `for`,
    /// `return`) instead of growing a placeholder `Unit`.
    fn compile_block_body(
        &mut self,
        block: &Block,
        is_loop_body: bool,
        trailing_value_dead: bool,
    ) -> BodyTail {
        let scope_base = self.locals.len();
        let stmt_count = block.stmts.len();
        let mut last = StmtValue::None;
        for (i, stmt) in block.stmts.iter().enumerate() {
            let is_last = i == stmt_count - 1;
            // A non-final statement's value is always dropped, here or by the
            // caller; a final one too when the caller said so.
            last = self.compile_stmt(stmt, !is_last || trailing_value_dead);
            if !is_last && matches!(last, StmtValue::Discard) {
                self.emit(Op::Pop);
            }
        }
        let value_expected = !trailing_value_dead;
        if value_expected && (block.stmts.is_empty() || matches!(last, StmtValue::None)) {
            // The body must still produce a value for whoever reads it.
            self.emit_const(Value::Unit);
            last = StmtValue::Discard;
        }
        let n = self.locals[scope_base..]
            .iter()
            .filter(|l| !l.in_env)
            .count();
        // A trailing slot declaration's value doubles as its slot storage:
        // `PopN` just consumed it, so a loop result pop would eat into the
        // loop frame (the `ForNext on non-iterable` misalignment). An
        // env-captured (`in_env`) trailing declaration instead leaves its
        // `DefineVar` value behind, which already serves as the result.
        let trailing_slot_decl = value_expected
            && matches!(last, StmtValue::Keep)
            && self.locals[scope_base..].last().is_some_and(|l| !l.in_env);
        if !value_expected {
            // Dead value: drop every local plus a pushed tail value.
            // `PopN { n }` drops `n + 1` values but keeps the top one as its
            // result, so settle that placeholder with a plain `Pop`.
            let values = n + usize::from(matches!(last, StmtValue::Discard));
            if values == 1 {
                // Common case (no locals, one tail value): one `Pop`.
                self.emit(Op::Pop);
            } else if values > 1 {
                self.emit(Op::PopN {
                    n: (values - 1) as u16,
                    span: block.span,
                });
                self.emit(Op::Pop);
            }
        } else {
            // Trailing slot declaration in a plain block: the stack holds
            // n values (the result IS the last local), not n+1 — PopN(n-1).
            // Otherwise the cleanup underflows (or corrupts silently in
            // release). Loop bodies keep PopN(n): see `is_loop_body`.
            let drop = if trailing_slot_decl && !is_loop_body {
                n.saturating_sub(1)
            } else {
                n
            };
            if drop > 0 {
                self.emit(Op::PopN {
                    n: drop as u16,
                    span: block.span,
                });
            }
        }
        self.locals.truncate(scope_base);
        BodyTail {
            needs_result_unit: trailing_slot_decl,
        }
    }

    fn compile_func_body(&mut self, scope: &str, block: &Block, params: &[Param]) -> Arc<Chunk> {
        let mut sub = Compiler::new();
        sub.type_scope = scope.to_string();
        sub.symbol_map = self.symbol_map.clone();
        sub.top_globals = self.top_globals.clone();
        sub.state_names = self.state_names.clone();
        sub.types = self.types.clone();
        sub.resolutions = self.resolutions.clone();
        sub.structs = self.structs.clone();
        sub.native_names = self.native_names.clone();
        sub.func_info = self.func_info.clone();
        sub.enums = self.enums.clone();
        sub.impl_methods = self.impl_methods.clone();
        sub.chunk.params = params.to_vec();
        sub.captured = scan_block_captured(block, params);
        let needs_env = params.iter().any(|p| sub.captured.contains(&p.name.name))
            || sub.scope_declares_captured(block);
        if needs_env {
            sub.emit(Op::EnterScope);
        }
        for (i, p) in params.iter().enumerate() {
            if sub.captured.contains(&p.name.name) {
                sub.emit(Op::LoadSlot(i as u16));
                sub.emit(Op::DefineVar(p.name.name.clone()));
                // DefineVar re-pushes the value; discard the leftover or
                // every later slot in this frame shifts by one per
                // captured param (spooky `h` reads `n`-class bugs).
                sub.emit(Op::Pop);
                sub.locals.push(Local {
                    name: p.name.name.clone(),
                    slot: i,
                    in_env: true,
                });
            } else {
                sub.locals.push(Local {
                    name: p.name.name.clone(),
                    slot: i,
                    in_env: false,
                });
            }
        }
        sub.stack_height = params.len();
        // Tail-take: a function ending in `return x` moves the local out of
        // its slot instead of deep-cloning it. Only an explicit `return`
        // qualifies: a bare trailing expression is discarded (named
        // functions return values only through `return`), so there is no
        // value to move.
        if let Some(last) = block.stmts.last() {
            let tail_name: Option<String> = match last {
                Stmt::Return {
                    value: Some(Expr::Ident { name, .. }),
                    ..
                } => Some(name.clone()),
                _ => None,
            };
            if let Some(name) = tail_name {
                let is_param = params.iter().any(|p| p.name.name == name);
                // Block-local check via exact binding collection (no
                // substring matching): only a real frame local may be
                // taken; outer bindings keep the cloning load.
                let mut bound = std::collections::HashSet::new();
                for s in &block.stmts[..block.stmts.len() - 1] {
                    match s {
                        Stmt::Decl { name: n, .. } => {
                            bound.insert(n.name.clone());
                        }
                        Stmt::Destructure { pat, .. } => {
                            super::capture::collect_pattern_bindings(pat, &mut bound);
                        }
                        _ => {}
                    }
                }
                let is_block_local = bound.contains(&name);
                // Slot homes only: an env-homed tail (captured param or
                // local, or any destructured binding — those always live
                // in the environment) shares env storage with closures
                // created in this frame (`MakeClosure` clones the
                // `EnvLink`, and deferred closures run after the
                // return) — taking would expose the `Unit` hole to
                // them. Slot homes are never captured (capture forces
                // env promotion), so the take is unobservable. Env
                // tails keep the cloning load via the normal path.
                // (`declare_local`: a Decl is slot-homed exactly when
                // the name is not captured; same for params.)
                let is_decl_bound = block.stmts[..block.stmts.len() - 1]
                    .iter()
                    .any(|s| matches!(s, Stmt::Decl { name: n, .. } if n.name == name));
                let is_slot_home = !sub.captured.contains(&name)
                    && (is_decl_bound || params.iter().any(|p| p.name.name == name));
                if (is_param || is_block_local) && is_slot_home {
                    // Compile the prefix normally (mirrors the
                    // `compile_block_body` statement loop), then take
                    // the tail local instead of cloning it.
                    let scope_base = sub.locals.len();
                    let n = block.stmts.len();
                    for stmt in &block.stmts[..n - 1] {
                        let v = sub.compile_stmt(stmt, true);
                        if matches!(v, StmtValue::Discard) {
                            sub.emit(Op::Pop);
                        }
                    }
                    let home = sub.resolve(&name);
                    let is_return = matches!(last, Stmt::Return { .. });
                    let span = last.span();
                    match home {
                        Resolved::Slot(slot) => {
                            sub.emit(Op::TakeSlot(slot as u16));
                        }
                        // Unreachable by the `is_slot_home` gate above
                        // (static home analysis); cloning load keeps
                        // the impossible path value-correct.
                        Resolved::Env => {
                            sub.emit(Op::LoadVar(name.clone(), span));
                        }
                        Resolved::State => {}
                    }
                    if is_return {
                        sub.emit(Op::Return);
                    }
                    // Mirror `compile_block_body` cleanup scoped to
                    // block-declared locals (params stay: the frame
                    // truncate discards them). The tail here is an
                    // Expr/Return, never a trailing `Keep` declaration,
                    // so `drop` is the plain slot count. (After an
                    // explicit `Return` this is dead code, matching the
                    // normal path which also emits cleanup after it.)
                    let slot_count = sub.locals[scope_base..]
                        .iter()
                        .filter(|l| !l.in_env)
                        .count();
                    if slot_count > 0 {
                        sub.emit(Op::PopN {
                            n: slot_count as u16,
                            span: block.span,
                        });
                    }
                    sub.locals.truncate(scope_base);
                    if needs_env {
                        sub.emit(Op::ExitScope);
                    }
                    sub.chunk.is_scalar = sub.is_scalar_chunk();
                    sub.inline_zero_arg_calls();
                    return Arc::new(sub.chunk);
                }
            }
        }
        // No `return` tail: the body's trailing expression is discarded and
        // the frame falls off with `unit`. This is the only way a named
        // function returns without an explicit `return`.
        sub.compile_block_body(block, false, true);
        if needs_env {
            sub.emit(Op::ExitScope);
        }
        sub.emit_const(Value::Unit);
        sub.inline_zero_arg_calls();
        Arc::new(sub.chunk)
    }

    fn compile_reordered_args(
        &mut self,
        func_name: &str,
        args: &[Expr],
        named: &[(zz_frontend::ast::Ident, Expr)],
    ) {
        let info = match self.func_info_get(func_name) {
            Some(fi) => fi.clone(),
            None => {
                for a in args {
                    self.compile_expr(a);
                }
                for (_, val) in named {
                    self.compile_expr(val);
                }
                return;
            }
        };
        let n = info.param_names.len();
        let mut slots: Vec<Option<Expr>> = vec![None; n];
        for (i, arg) in args.iter().enumerate() {
            if i < n {
                slots[i] = Some(arg.clone());
            }
        }
        for (name, val) in named {
            if let Some(i) = info.param_names.iter().position(|pn| pn == &name.name) {
                if slots[i].is_none() {
                    slots[i] = Some(val.clone());
                }
            }
        }
        for (i, slot) in slots.iter_mut().enumerate() {
            if slot.is_none() {
                if let Some(Some(default)) = info.defaults.get(i) {
                    *slot = Some(default.as_ref().clone());
                }
            }
        }
        for slot in slots.iter().flatten() {
            self.compile_expr(slot);
        }
    }

    /// Count `{expr}` params in an SQL Fmt arg (0 for plain strings).
    fn fmt_param_count(arg: &Expr) -> usize {
        match arg {
            Expr::Fmt { parts, .. } => parts
                .iter()
                .filter(|p| matches!(p, FmtPart::Expr(_, _)))
                .count(),
            Expr::Paren { expr, .. } => Self::fmt_param_count(expr),
            _ => 0,
        }
    }

    /// Total native argc for a `sqlz.query`/`sqlz.exec` call site:
    /// receiver + template + bound params (+1 struct marker for query
    /// when the checker resolved an `[Struct]` element type).
    fn db_call_argc(&self, args: &[Expr], span: Span) -> usize {
        let nparams = args.first().map(Self::fmt_param_count).unwrap_or(0);
        // Path-form call site: `args` holds ONLY user args ([sql]);
        // receiver already emitted separately. CallMethod pops `argc`
        // args then pops recv, so argc = template + params (+ marker).
        let base = 1 + nparams;
        if self.db_query_struct(span).is_some() {
            base + 1
        } else {
            base
        }
    }

    /// Resolve the `[Struct]` element type for a `sqlz.query` call site
    /// from the checker's span map (the call's own span carries the
    /// unified return type, which includes the `let x: [User]` annotation).
    fn db_query_struct(&self, span: Span) -> Option<String> {
        let ty = self.type_of(span)?;
        match ty {
            zz_checker::Type::Array(inner) => match inner.as_ref() {
                zz_checker::Type::Struct(name, _) => Some(name.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Compile `mydb.query(sql)` / `mydb.exec(sql)` args into
    /// `[recv, template, p1..pn, marker?]`:
    /// - receiver as normal,
    /// - SQL Fmt in DbQuery mode (template with `?N` + bound values),
    ///   plain Str as a zero-param template,
    /// - trailing `__struct:Name` marker for query when the return
    ///   element type is a known struct (drives row-to-struct mapping).
    ///
    /// NOTE: at this Path-form call site, `args` holds ONLY the user
    /// args (`[sql]`); the receiver (`parts[0]`) was already emitted as
    /// LoadSlot/LoadVar above. So the SQL is `args[0]`, not `args[1]`.
    fn compile_db_args(&mut self, args: &[Expr], span: Span) {
        if let Some(sql) = args.first() {
            let prev = std::mem::replace(&mut self.in_db_query, true);
            self.compile_expr(sql);
            self.in_db_query = prev;
        }
        if let Some(name) = self.db_query_struct(span) {
            self.emit_const(Value::Str(format!("__struct:{name}").into()));
        }
    }

    /// Total native argc for a module-namespace call
    /// (`pg.query(db, sql)`, `sqlz.query(db, sql)`, ...): the handle is a
    /// normal arg, so argc = db + template + bound params (+1 struct
    /// marker for query when the checker resolved `[Struct]`, + named).
    fn module_db_call_argc(
        &self,
        args: &[Expr],
        named: &[(zz_frontend::ast::Ident, Expr)],
        span: Span,
    ) -> usize {
        let nparams = args.get(1).map(Self::fmt_param_count).unwrap_or(0);
        let base = 2 + nparams + args.len().saturating_sub(2) + named.len();
        if self.db_query_struct(span).is_some() {
            base + 1
        } else {
            base
        }
    }

    /// Compile `pg.query(db, sql)` / `sqlz.exec(db, sql)` args into
    /// `[db, template, p1..pn, marker?]` for `CallNative`:
    /// - args[0] (the handle) as normal,
    /// - args[1] (the SQL) in DbQuery mode,
    /// - trailing `__struct:Name` marker for query when typed.
    fn compile_module_db_args(
        &mut self,
        args: &[Expr],
        named: &[(zz_frontend::ast::Ident, Expr)],
        span: Span,
    ) {
        if let Some(db) = args.first() {
            self.compile_expr(db);
        }
        if let Some(sql) = args.get(1) {
            let prev = std::mem::replace(&mut self.in_db_query, true);
            self.compile_expr(sql);
            self.in_db_query = prev;
        }
        for extra in args.iter().skip(2) {
            self.compile_expr(extra);
        }
        for (_, val) in named {
            self.compile_expr(val);
        }
        // Only `query` carries a struct marker (`exec` returns int).
        if self.db_query_struct(span).is_some() {
            self.emit_const(Value::Str(
                format!("__struct:{}", self.db_query_struct(span).unwrap()).into(),
            ));
        }
    }

    /// True when a Path-form call `recv.method` targets a db handle:
    /// either the module-qualified `sqlz.query`/`std.sqlz.query`
    /// (receiver is the module namespace) or a method on a local whose
    /// checker type is `Db`. Falls back to
    /// name-only match when type info is absent (untyped
    /// `compile_program` path, e.g. tests/REPL snippets).
    fn is_db_path(&self, parts: &[String]) -> bool {
        if parts.len() != 2 {
            return false;
        }
        if !matches!(parts[1].as_str(), "query" | "exec" | "close" | "open") {
            return false;
        }
        if parts[0] == "sqlz" || parts[0] == "std" {
            return true;
        }
        // Type-driven: receiver local resolved to Db by the checker.
        // The span map keys full call spans, not ident spans, so consult
        // the struct/type tables indirectly: check `types` for any entry
        // — when typed info exists we trust method-name + Db namespace
        // registration instead (checker already gated the call).
        if self.types.is_some() {
            return true;
        }
        // Untyped path: accept query/exec/close on any receiver; the
        // runtime `lookup_method` will resolve `sqlz.*` or error clearly.
        true
    }

    fn compile_closure_body(&mut self, body: &Expr, params: &[Param]) -> Arc<Chunk> {
        let mut sub = Compiler::new();
        sub.type_scope = self.type_scope.clone();
        sub.top_globals = self.top_globals.clone();
        sub.state_names = self.state_names.clone();
        sub.types = self.types.clone();
        sub.resolutions = self.resolutions.clone();
        sub.structs = self.structs.clone();
        sub.native_names = self.native_names.clone();
        sub.func_info = self.func_info.clone();
        sub.enums = self.enums.clone();
        sub.impl_methods = self.impl_methods.clone();
        sub.chunk.params = params.to_vec();
        sub.captured = scan_closure_captured(body, params);
        let needs_env = params.iter().any(|p| sub.captured.contains(&p.name.name));
        if needs_env {
            sub.emit(Op::EnterScope);
        }
        for (i, p) in params.iter().enumerate() {
            if sub.captured.contains(&p.name.name) {
                sub.emit(Op::LoadSlot(i as u16));
                sub.emit(Op::DefineVar(p.name.name.clone()));
                // DefineVar re-pushes the value; discard (see
                // `compile_func_body` — same one-slot-per-capture shift).
                sub.emit(Op::Pop);
                sub.locals.push(Local {
                    name: p.name.name.clone(),
                    slot: i,
                    in_env: true,
                });
            } else {
                sub.locals.push(Local {
                    name: p.name.name.clone(),
                    slot: i,
                    in_env: false,
                });
            }
        }
        sub.stack_height = params.len();
        // Tail-take for closures: `|doc| doc` moves an *uncaptured*
        // param out instead of deep-cloning. Slot homes only: an
        // env-homed (captured) param lives in the shared definition
        // environment, so taking would corrupt later calls; outer
        // bindings keep the cloning load.
        if let Expr::Ident { name, .. } = body {
            if params.iter().any(|p| &p.name.name == name) && !sub.captured.contains(name) {
                match sub.resolve(name) {
                    Resolved::Slot(slot) => {
                        sub.emit(Op::TakeSlot(slot as u16));
                    }
                    // Unreachable (uncaptured params are slots);
                    // cloning load keeps it value-correct.
                    Resolved::Env => {
                        sub.compile_expr(body);
                        if needs_env {
                            sub.emit(Op::ExitScope);
                        }
                        sub.chunk.is_scalar = sub.is_scalar_chunk();
                        sub.inline_zero_arg_calls();
                        return Arc::new(sub.chunk);
                    }
                    Resolved::State => {}
                }
                if needs_env {
                    sub.emit(Op::ExitScope);
                }
                sub.chunk.is_scalar = sub.is_scalar_chunk();
                sub.inline_zero_arg_calls();
                return Arc::new(sub.chunk);
            }
        }
        sub.compile_expr(body);
        if needs_env {
            sub.emit(Op::ExitScope);
        }
        sub.chunk.is_scalar = sub.is_scalar_chunk();
        sub.inline_zero_arg_calls();
        Arc::new(sub.chunk)
    }

    /// Compile `expr`, wrapping each maximal pure region that reads `state`
    /// in one `StateBatchBegin`/`StateBatchEnd` (one lock acquisition).
    ///
    /// R1: a pure region is a maximal subexpression with no call of any kind.
    /// R2: for a call, the cell (receiver + arguments) is the region, and the
    /// call op closes it before running. R4: inside `atomic { }` the block
    /// already holds the lock, so no batch is emitted.
    fn compile_expr(&mut self, expr: &Expr) {
        if self.in_atomic_depth == 0 && self.in_batch_depth == 0 {
            let reads = self.expr_reads_state_direct(expr);
            if zz_frontend::ast::call_cell_is_pure(expr) && reads {
                // R2: one region for the whole call cell; `emit` closes it
                // immediately before the call op.
                self.in_batch_depth += 1;
                self.pending_call_region = true;
                self.emit(Op::StateBatchBegin(expr.span()));
                self.compile_expr_inner(expr);
                if self.pending_call_region {
                    // No call op was emitted (e.g. enum construction).
                    self.pending_call_region = false;
                    self.in_batch_depth -= 1;
                    self.emit(Op::StateBatchEnd(expr.span()));
                }
                return;
            }
            if zz_frontend::ast::expr_is_pure(expr) && reads {
                self.in_batch_depth += 1;
                self.emit(Op::StateBatchBegin(expr.span()));
                self.compile_expr_inner(expr);
                self.in_batch_depth -= 1;
                self.emit(Op::StateBatchEnd(expr.span()));
                return;
            }
        }
        self.compile_expr_inner(expr);
    }

    /// State names read directly by `expr` (no bodies), matching the shared
    /// pure-region analysis used by the checker and the AOT lowering.
    fn expr_reads_state_direct(&self, expr: &Expr) -> bool {
        !zz_frontend::ast::expr_state_reads(expr, &|n| self.state_names.contains(n)).is_empty()
    }

    fn compile_expr_inner(&mut self, expr: &Expr) {
        // Take-restore `len(s.f)` (#242): no container or field clone.
        if self.try_emit_len_field(expr) {
            return;
        }
        match expr {
            Expr::Int { value, .. } => self.emit_const(Value::Int(*value)),
            Expr::Float { value, .. } => self.emit_const(Value::Float(*value)),
            Expr::Str { value, .. } => self.emit_const(Value::Str(value.clone().into())),
            Expr::Bool { value, .. } => self.emit_const(Value::Bool(*value)),
            Expr::Break { span, .. } => {
                self.emit(Op::Break(*span));
            }
            Expr::Continue { span, .. } => {
                self.emit(Op::Continue(*span));
            }
            Expr::Ident { name, span, .. } => {
                // Move-take: the single `x` load in `x = f(x, ...)` takes
                // instead of cloning (flag set by the Assign arm, consumed
                // here exactly once — the home must still match, guarding
                // against shadowed lookalikes).
                if let Some((flag_var, flag_home)) = self.move_take.clone() {
                    if flag_var == *name {
                        let home = match self.resolve(name) {
                            Resolved::Slot(slot) => TakeHome::Slot(slot as u16),
                            Resolved::Env => TakeHome::Env(name.clone()),
                            Resolved::State => return,
                        };
                        if home == flag_home {
                            self.move_take = None;
                            match home {
                                TakeHome::Slot(slot) => self.emit(Op::TakeSlot(slot)),
                                TakeHome::Env(n) => self.emit(Op::TakeVar(n, *span)),
                            }
                            return;
                        }
                    }
                }
                match self.resolve(name) {
                    Resolved::Slot(slot) => self.emit(Op::LoadSlot(slot as u16)),
                    Resolved::Env => self.emit(Op::LoadVar(name.clone(), *span)),
                    Resolved::State => {
                        if self.in_atomic_depth > 0 {
                            // R4: the `atomic { }` frame holds the lock.
                            self.emit(Op::LoadState(name.clone(), *span));
                        } else {
                            self.in_batch_depth += 1;
                            if self.in_batch_depth == 1 {
                                self.emit(Op::StateBatchBegin(*span));
                            }
                            self.emit(Op::LoadState(name.clone(), *span));
                            if self.in_batch_depth == 1 {
                                self.emit(Op::StateBatchEnd(*span));
                            }
                            self.in_batch_depth -= 1;
                        }
                    }
                }
            }
            Expr::Path {
                parts,
                span,
                node_id,
                ..
            } => self.compile_path_load(parts, *span, *node_id),
            Expr::Paren { expr, .. } => self.compile_expr(expr),
            Expr::Unary { op, expr, span, .. } => {
                self.compile_expr(expr);
                // Type-driven fast path: int negation.
                if matches!(op, zz_frontend::ast::UnOp::Neg)
                    && matches!(self.type_of(expr.span()), Some(zz_checker::Type::Int))
                {
                    self.emit(Op::IntNeg(*span));
                } else {
                    self.emit(Op::UnOp(*op, *span));
                }
            }
            Expr::Binary {
                op,
                left,
                right,
                span,
                ..
            } => match op {
                BinOp::And => {
                    // Short-circuit: exactly one branch executes, so the
                    // linear walk must not count both pushes. Reset to
                    // `pre` on each path; both converge at pre+1.
                    let pre = self.stack_height;
                    self.compile_expr(left);
                    let j = self.emit_jump(JumpKind::IfFalse);
                    self.compile_expr(right);
                    // A statically `Bool` operand already is the branch
                    // value: `Truthy` is pure dispatch tax (one per `&&`/
                    // `||` operand in every comparison chain).
                    if !self.is_bool(right) {
                        self.emit(Op::Truthy);
                    }
                    let j2 = self.emit_jump(JumpKind::Always);
                    self.patch_jump(j);
                    self.stack_height = pre;
                    self.emit_const(Value::Bool(false));
                    self.patch_jump(j2);
                }
                BinOp::Or => {
                    // Same single-branch discipline as `And` above.
                    let pre = self.stack_height;
                    self.compile_expr(left);
                    let j = self.emit_jump(JumpKind::IfTrue);
                    self.compile_expr(right);
                    if !self.is_bool(right) {
                        self.emit(Op::Truthy);
                    }
                    let j2 = self.emit_jump(JumpKind::Always);
                    self.patch_jump(j);
                    self.stack_height = pre;
                    self.emit_const(Value::Bool(true));
                    self.patch_jump(j2);
                }
                BinOp::Elvis => {
                    self.compile_expr(left);
                    self.emit(Op::Elvis(*span));
                    self.compile_expr(right);
                    self.emit(Op::ElvisResult);
                }
                _ => {
                    // Comparisons fuse in value position too: a disjunct of
                    // `c == "a" || c == "e" || ...` reaches here through the
                    // generic walk (only the whole condition goes through
                    // `try_slot_compare`), and the fused ops push the same
                    // `Bool` — one dispatch instead of `LoadSlot PushConst
                    // BinOp` per operand.
                    if let Some(fused) = self.try_slot_compare(expr) {
                        self.emit(fused);
                        return;
                    }
                    // Integer arithmetic with a literal RHS (`fib(n - 1)`,
                    // `x := n + 1`) is one fused push.
                    if let Some(fused) = self.try_push_slot_int(expr) {
                        self.emit(fused);
                        return;
                    }
                    // Type-driven fast path: if both operands are Int,
                    // emit unboxed integer ops that skip generic dispatch.
                    if matches!(self.type_of(left.span()), Some(zz_checker::Type::Int))
                        && matches!(self.type_of(right.span()), Some(zz_checker::Type::Int))
                    {
                        self.compile_expr(left);
                        self.compile_expr(right);
                        match op {
                            BinOp::Add => self.emit(Op::IntAdd(*span)),
                            BinOp::Sub => self.emit(Op::IntSub(*span)),
                            BinOp::Mul => self.emit(Op::IntMul(*span)),
                            BinOp::Div => self.emit(Op::IntDiv(*span)),
                            BinOp::Rem => self.emit(Op::IntRem(*span)),
                            BinOp::Lt => self.emit(Op::IntLt(*span)),
                            BinOp::Gt => self.emit(Op::IntGt(*span)),
                            BinOp::Le => self.emit(Op::IntLe(*span)),
                            BinOp::Ge => self.emit(Op::IntGe(*span)),
                            BinOp::Eq => self.emit(Op::IntEq(*span)),
                            BinOp::Ne => self.emit(Op::IntNe(*span)),
                            _ => {
                                // Pow, etc. fall through to generic.
                                self.emit(Op::BinOp(*op, *span));
                            }
                        }
                    } else {
                        // Pure regions are opened by `compile_expr`; an
                        // impure binary (a call on either side) splits at the
                        // call, which closes its own argument region (R2/R3).
                        self.compile_expr(left);
                        self.compile_expr(right);
                        self.emit(Op::BinOp(*op, *span));
                    }
                }
            },
            Expr::Call {
                callee,
                args,
                named,
                span,
                ..
            } => match callee.as_ref() {
                Expr::Path {
                    parts, span: pspan, ..
                } => {
                    let raw_name = parts.join(".");
                    // Canonical `std.*` seeds only (single source:
                    // `zz_checker::canonical_std_name`): prefer the
                    // as-written spelling when it is registered (orphans
                    // like `vec.reverse`, user definitions, import
                    // copies), else the canonical spelling when the head
                    // is the module namespace. A local with the same head
                    // keeps its spelling (`resolve` returns `Env` only
                    // with no local binding).
                    let raw_known = self.func_info.contains_key(&raw_name)
                        || self
                            .native_names
                            .as_ref()
                            .is_some_and(|n| n.contains(&raw_name));
                    let func_name: String = if !raw_known
                        && !raw_name.starts_with("std.")
                        && matches!(self.resolve(&parts[0]), Resolved::Env)
                    {
                        match zz_checker::canonical_std_name(&raw_name) {
                            Some(canon)
                                if self.func_info.contains_key(&canon)
                                    || self
                                        .native_names
                                        .as_ref()
                                        .is_some_and(|n| n.contains(&canon)) =>
                            {
                                canon
                            }
                            _ => raw_name,
                        }
                    } else {
                        raw_name
                    };
                    // Enum construction (`Token.IntLit(1)`) builds a
                    // qualified `Object`, not a call. Type-driven: the
                    // checker resolved this call to `Type::Enum`, so no
                    // name tables are needed — and real functions keep
                    // working when types are absent (untyped REPL path
                    // falls through to the generic call below).
                    if parts.len() >= 2 {
                        if let Some(zz_checker::Type::Enum(enum_name, _)) =
                            self.type_of(*span).cloned()
                        {
                            // Real functions keep their meaning: a call
                            // whose path names a known function (e.g. an
                            // enum-typed helper declared after the enum)
                            // is a call, never construction — even when
                            // its inferred type is that enum. Likewise the
                            // trailing component must really be a variant
                            // of that enum (locals holding enum-typed
                            // closures are invisible here; they keep the
                            // runtime CallPath fallback below). Mirrors
                            // the checker's and tree-walker's miss-only
                            // rules.
                            let variant = parts.last().cloned().unwrap_or_default();
                            let known_func = self.func_info_contains(&func_name)
                                || {
                                    let suffix = format!(".{func_name}");
                                    let mut hits: Vec<&String> = self
                                        .func_info
                                        .keys()
                                        .filter(|k| k.ends_with(suffix.as_str()))
                                        .collect();
                                    hits.sort_unstable();
                                    hits.dedup();
                                    hits.len() == 1
                                }
                                || self
                                    .native_names
                                    .as_ref()
                                    .is_some_and(|n| zz_checker::contains_std(n, &func_name));
                            let is_variant = self
                                .enums
                                .as_ref()
                                .and_then(|t| t.get(&enum_name))
                                .is_some_and(|sig| sig.variants.iter().any(|(v, _)| v == &variant));
                            if !known_func && is_variant {
                                for a in args {
                                    self.compile_expr(a);
                                }
                                // Named args are a checker error; compile
                                // positionally so codegen never drops values
                                // silently on unchecked paths.
                                for (_, v) in named {
                                    self.compile_expr(v);
                                }
                                self.emit(Op::MakeEnum {
                                    enum_name,
                                    variant,
                                    argc: (args.len() + named.len()) as u16,
                                    span: *span,
                                });
                                return;
                            }
                        }
                    }
                    // Untyped compiles intentionally fall through to the
                    // generic call below: the runtime `CallPath` fallback
                    // resolves enums with full environment visibility
                    // (locals and globals shadow type names — the compiler
                    // cannot see env bindings, so it must not decide).
                    // Fused spawn: `task.spawn(|params| body)` with a
                    // closure literal compiles to a single SpawnClosure
                    // op — no FuncValue box, no args Vec, no native
                    // dispatch. Behaviorally identical; anything else
                    // (variables, extra/named args) keeps the generic
                    // path with its arity errors.
                    if func_name == "task.spawn" && named.is_empty() && args.len() == 1 {
                        if let Expr::Closure { params, body, .. } = &args[0] {
                            let chunk = self.compile_closure_body(body, params);
                            self.emit(Op::SpawnClosure {
                                params: params.clone(),
                                chunk,
                                span: *span,
                                defaults: Vec::new(),
                            });
                            return;
                        }
                    }
                    // Method form: `mydb.query(sql)` / `mydb.exec(sql)` —
                    // pure ident chains parse as Path; the receiver is a
                    // local, NOT a module namespace. The SQL arg compiles
                    // in DbQuery mode (template + bound params).
                    //
                    // A leading component that resolves to a slot/env LOCAL
                    // is a receiver; a module namespace (`sqlz`, `pg`,
                    // `postgres`, `my`, `mysql`, `std`) takes the
                    // free-function branch below (`is_module_db_call`).
                    let leading_is_module_ns =
                        matches!(
                            parts[0].as_str(),
                            "sqlz" | "pg" | "postgres" | "my" | "mysql" | "std"
                        ) && matches!(self.resolve(&parts[0]), Resolved::Env);
                    let is_db_call = parts.len() == 2
                        && matches!(parts[1].as_str(), "query" | "exec")
                        && !leading_is_module_ns
                        && self.is_db_path(parts)
                        && !self
                            .native_names
                            .as_ref()
                            .is_some_and(|n| zz_checker::contains_std(n, &parts.join(".")));
                    // Free-function form with explicit receiver:
                    // `pg.query(db, sql)`, `my.exec(db, sql)`,
                    // `sqlz.query(db, sql)`,
                    // `std.sqlz.postgres.exec(db, sql)`, ... The db handle
                    // is args[0], the SQL (args[1]) compiles in DbQuery
                    // mode exactly like the method form.
                    let db_module_prefix = if parts.len() >= 2 {
                        parts[..parts.len() - 1].join(".")
                    } else {
                        String::new()
                    };
                    let is_module_db_call = matches!(
                        parts.last().map(String::as_str),
                        Some("query") | Some("exec")
                    ) && matches!(
                        db_module_prefix.as_str(),
                        "sqlz"
                            | "std.sqlz"
                            | "pg"
                            | "postgres"
                            | "std.sqlz.postgres"
                            | "my"
                            | "mysql"
                            | "std.sqlz.mysql"
                    ) && leading_is_module_ns
                        && args.len() + named.len() >= 2;
                    let is_input = parts.len() == 1
                        && parts[0] == "input"
                        && args.len() <= 1
                        && named.is_empty();
                    let is_range = parts.len() == 1
                        && parts[0] == "range"
                        && args.len() + named.len() < 3
                        && named.is_empty();
                    // `print`/`println` are variadic (#713): named values are
                    // ordinary extra arguments, never parameter reordering.
                    let variadic_print = crate::runtime::is_variadic_native(&func_name);
                    let has_named_or_defaults = !variadic_print
                        && (!named.is_empty()
                            || self
                                .func_info
                                .get(&func_name)
                                .is_some_and(|fi| fi.has_default.iter().any(|&d| d)));

                    let argc = if is_input {
                        1
                    } else if is_range {
                        3
                    } else if has_named_or_defaults {
                        self.func_info
                            .get(&func_name)
                            .map_or(args.len() + named.len(), |fi| fi.param_names.len())
                    } else {
                        args.len() + named.len()
                    };

                    // A namespaced top-level closure promoted to a slot
                    // (`ns.foo(...)` where `ns.foo` resolves directly) is a
                    // plain function call, not a method call or env lookup.
                    if let Resolved::Slot(slot) = self.resolve(&parts.join(".")) {
                        self.emit(Op::LoadSlot(slot as u16));
                        if is_range {
                            if args.len() == 1 {
                                self.emit_const(Value::Int(0));
                                self.compile_expr(&args[0]);
                                self.emit_const(Value::Int(1));
                            } else if args.len() == 2 {
                                self.compile_expr(&args[0]);
                                self.compile_expr(&args[1]);
                                self.emit_const(Value::Int(1));
                            } else {
                                for a in args {
                                    self.compile_expr(a);
                                }
                            }
                        } else if has_named_or_defaults {
                            self.compile_reordered_args(&func_name, args, named);
                        } else {
                            for a in args {
                                self.compile_expr(a);
                            }
                        }
                        if is_input && args.is_empty() {
                            self.emit_const(Value::Str(String::new().into()));
                        }
                        self.emit(Op::Call {
                            argc: argc as u16,
                            span: *span,
                        });
                    } else if let Resolved::Slot(slot) = self.resolve(&parts[0]) {
                        self.emit(Op::LoadSlot(slot as u16));
                        for part in &parts[1..parts.len() - 1] {
                            self.emit(Op::GetField(part.clone(), *pspan));
                        }
                        if is_db_call {
                            self.compile_db_args(args, *span);
                            self.emit(Op::CallMethod {
                                name: parts.last().unwrap().clone(),
                                argc: self.db_call_argc(args, *span) as u16,
                                span: *span,
                                recv_home: None,
                            });
                            // Skip the trailing generic CallMethod below —
                            // the db call is fully emitted.
                            return;
                        }
                        if is_range {
                            if args.len() == 1 {
                                self.emit_const(Value::Int(0));
                                self.compile_expr(&args[0]);
                                self.emit_const(Value::Int(1));
                            } else if args.len() == 2 {
                                self.compile_expr(&args[0]);
                                self.compile_expr(&args[1]);
                                self.emit_const(Value::Int(1));
                            } else {
                                for a in args {
                                    self.compile_expr(a);
                                }
                            }
                        } else if has_named_or_defaults {
                            self.compile_reordered_args(&func_name, args, named);
                        } else {
                            for a in args {
                                self.compile_expr(a);
                            }
                        }
                        if is_input {
                            self.emit_const(Value::Str(String::new().into()));
                        }
                        // Ident receiver, plain call: the slot table already
                        // carries its declared type, so a variant method can
                        // take the static native form (see
                        // `variant_method_native`). Paths with field access
                        // (`a.b.unwrap_or(0)`) keep the dynamic op.
                        let recv_ty = self.chunk.slot_types.get(slot).and_then(Option::as_ref);
                        let static_form = parts.len() == 2
                            && named.is_empty()
                            && !is_range
                            && !has_named_or_defaults;
                        let native = if static_form {
                            recv_ty
                                .and_then(Self::variant_ns)
                                .and_then(|ns| self.variant_method_native(ns, &parts[1]))
                        } else {
                            None
                        };
                        // Struct receiver + provable `Type.method` target:
                        // take the path-call frame entry (see
                        // `resolved_method`).
                        let resolved = if static_form {
                            self.resolved_method(recv_ty, &parts[1])
                        } else {
                            None
                        };
                        match (native, resolved) {
                            (Some(native), _) => self.emit(Op::CallNative {
                                name: native,
                                // Receiver first, then the call's arguments.
                                argc: (args.len() + 1) as u16,
                                span: *span,
                            }),
                            (None, Some((type_name, joined))) => self.emit(Op::CallPath {
                                parts: vec![type_name, parts[1].clone()],
                                joined,
                                argc: (args.len() + 1) as u16,
                                span: *span,
                                pspan: *pspan,
                                recv_home: Some(TakeHome::Slot(slot as u16)),
                            }),
                            (None, None) => self.emit(Op::CallMethod {
                                name: parts.last().unwrap().clone(),
                                argc: argc as u16,
                                span: *span,
                                recv_home: None,
                            }),
                        }
                    } else {
                        // Env-path receiver (e.g. top-level `mydb` lives in
                        // env, not a slot). Method-form db calls need
                        // DbQuery treatment here too — same as the slot
                        // path above. The if/else chain below handles
                        // emission; guard each generic branch so db args
                        // are compiled exactly once.
                        if is_db_call {
                            match self.resolve(&parts[0]) {
                                Resolved::Slot(slot) => self.emit(Op::LoadSlot(slot as u16)),
                                Resolved::Env => self.emit(Op::LoadVar(parts[0].clone(), *pspan)),
                                Resolved::State => {
                                    self.emit(Op::LoadState(parts[0].clone(), *pspan))
                                }
                            }
                            for part in &parts[1..parts.len() - 1] {
                                self.emit(Op::GetField(part.clone(), *pspan));
                            }
                            self.compile_db_args(args, *span);
                            self.emit(Op::CallMethod {
                                name: parts.last().unwrap().clone(),
                                argc: self.db_call_argc(args, *span) as u16,
                                span: *span,
                                recv_home: None,
                            });
                        } else if is_module_db_call {
                            // Free-function form with explicit receiver
                            // (`pg.query(db, sql)`): handle is a normal
                            // arg, SQL splits to template + bound params.
                            self.compile_module_db_args(args, named, *span);
                            let argc = self.module_db_call_argc(args, named, *span);
                            if self
                                .native_names
                                .as_ref()
                                .is_some_and(|n| zz_checker::contains_std(n, &func_name))
                            {
                                self.emit(Op::CallNative {
                                    name: func_name.clone(),
                                    argc: argc as u16,
                                    span: *span,
                                });
                            } else {
                                self.emit(Op::CallPath {
                                    parts: parts.clone(),
                                    joined: parts.join("."),
                                    argc: argc as u16,
                                    span: *span,
                                    pspan: *pspan,
                                    recv_home: None,
                                });
                            }
                        } else if is_range {
                            if args.len() == 1 {
                                self.emit_const(Value::Int(0));
                                self.compile_expr(&args[0]);
                                self.emit_const(Value::Int(1));
                            } else if args.len() == 2 {
                                self.compile_expr(&args[0]);
                                self.compile_expr(&args[1]);
                                self.emit_const(Value::Int(1));
                            } else {
                                for a in args {
                                    self.compile_expr(a);
                                }
                            }
                        } else if variadic_print {
                            // Named values are just extra print arguments.
                            for a in args {
                                self.compile_expr(a);
                            }
                            for (_, val) in named {
                                self.compile_expr(val);
                            }
                        } else if has_named_or_defaults {
                            self.compile_reordered_args(&func_name, args, named);
                        } else if !is_db_call && !is_module_db_call {
                            // Variadic print/println literal fast path: when all
                            // args are string literals, join them at compile time
                            // and emit a single `__zz_io_stdout_write(joined)`
                            // instead of `MakeArray` + `CallNative(__zz_io_print_args)`.
                            // Must run before arg compilation to avoid stack
                            // pollution from unused compiled args.
                            let is_variadic_print_call =
                                matches!(func_name.as_str(), "print" | "println")
                                    && (args.is_empty() && named.is_empty()
                                        || args.len() + named.len() >= 2)
                                    && !matches!(self.resolve(&parts[0]), Resolved::Slot(_));
                            if is_variadic_print_call {
                                let all_str_lits = args
                                    .iter()
                                    .chain(named.iter().map(|(_, v)| v))
                                    .all(|a| matches!(a, Expr::Str { .. }));
                                if all_str_lits {
                                    let is_println = matches!(func_name.as_str(), "println");
                                    let joined: String = args
                                        .iter()
                                        .filter_map(|a| match a {
                                            Expr::Str { value, .. } => Some(value.as_str()),
                                            _ => None,
                                        })
                                        .collect::<Vec<_>>()
                                        .join(" ");
                                    let final_str = if is_println {
                                        format!("{joined}\n")
                                    } else {
                                        joined
                                    };
                                    self.emit_const(Value::Str(final_str.into()));
                                    self.emit(Op::CallNative {
                                        name: "__zz_io_stdout_write".into(),
                                        argc: 1,
                                        span: *span,
                                    });
                                    return;
                                }
                            }
                            // (db calls already emitted above with CallMethod
                            // or CallNative; compiling args again would
                            // duplicate them.)
                            for a in args {
                                self.compile_expr(a);
                            }
                        }
                        if is_input {
                            self.emit_const(Value::Str(String::new().into()));
                        }
                        // Variadic print/println: unshadowed calls with 0
                        // or >=2 args expand to `__zz_io_print_args([args],
                        // " ", newline)` at the call site. Args are already
                        // compiled on the stack by the loop above. 1-arg
                        // calls keep going through the pure-ZZ body.
                        //
                        // Only bare-name calls to `print`/`println` are
                        // variadic. `resolve` returns a local `Slot` only
                        // when a local binding shadows the name — those
                        // calls fall through to normal resolution and
                        // error appropriately (e.g. `print := 5;
                        // print("a","b")` fails because `5` isn't callable).
                        // Module-level `func print(...)` is resolved to a
                        // namespaced `cname` (e.g. `main.print`) by the
                        // checker, so `matches!(cname, "print" | "println")`
                        // is false and the variadic path does not fire —
                        // the user's function is called instead.
                        let is_variadic_print_call =
                            matches!(func_name.as_str(), "print" | "println")
                                && (args.is_empty() && named.is_empty()
                                    || args.len() + named.len() >= 2)
                                && !matches!(self.resolve(&parts[0]), Resolved::Slot(_));
                        if is_variadic_print_call {
                            self.emit(Op::MakeArray(args.len() as u16));
                            self.emit_const(Value::Str(String::from(" ").into()));
                            self.emit_const(Value::Bool(matches!(func_name.as_str(), "println")));
                            self.emit(Op::CallNative {
                                name: "__zz_io_print_args".into(),
                                argc: 3,
                                span: *span,
                            });
                            return;
                        }
                        // Single-argument fast path: `print(v)`/`println(v)`
                        // call `__zz_io_print_one`/`__zz_io_println_one`
                        // directly, skipping the pure-ZZ body's generic
                        // instantiation and the intermediate `Value::Str`.
                        // Must come after the variadic check (1-arg calls
                        // don't match `args.is_empty() || args.len() >= 2`).
                        let is_one_arg_print_call =
                            matches!(func_name.as_str(), "print" | "println")
                                && args.len() == 1
                                && named.is_empty()
                                && !matches!(self.resolve(&parts[0]), Resolved::Slot(_));
                        if is_one_arg_print_call {
                            let is_println = matches!(func_name.as_str(), "println");
                            self.compile_expr(&args[0]);
                            self.emit(Op::CallNative {
                                name: if is_println {
                                    "__zz_io_println_one".into()
                                } else {
                                    "__zz_io_print_one".into()
                                },
                                argc: 1,
                                span: *span,
                            });
                            return;
                        }
                        // (db calls already emitted above — skip so we don't
                        // emit a second call op.)
                        if is_db_call || is_module_db_call {
                            // Already emitted. Do nothing.
                        } else if !is_range
                            && !has_named_or_defaults
                            && self
                                .native_names
                                .as_ref()
                                .is_some_and(|n| zz_checker::contains_std(n, &func_name))
                        {
                            self.emit(Op::CallNative {
                                name: func_name,
                                argc: argc as u16,
                                span: *span,
                            });
                        } else {
                            // Top-level/env receiver (e.g. `c.inc()`): copy the
                            // mutated `self` back to the binding so `impl`
                            // method mutations persist. For promoted/embedded
                            // methods (`zaid.area()` where `area` lives on the
                            // embedded `Base`), `self` is the embedded
                            // sub-struct, not the outer binding; the runtime
                            // write-back guard below skips those so the outer
                            // struct is never corrupted by a mismatched type.
                            //
                            // Module-qualified free-function calls
                            // (`ns_collision.helper(x)` where `helper` is a
                            // free func under module `ns_collision`) must NOT
                            // get a write-back: `ns_collision` is a namespace,
                            // not a receiver, so writing the call's `self`
                            // back to `env["ns_collision"]` would clobber an
                            // unrelated global binding that happens to share
                            // the module's name. Only real object-receiver
                            // method calls (whose `head.method` is not a
                            // registered free function) keep the write-back.
                            let head = parts[0].clone();
                            let joined = parts.join(".");
                            let recv_home = if self.func_info_contains(&joined) {
                                None
                            } else {
                                Some(TakeHome::Env(head))
                            };
                            self.emit(Op::CallPath {
                                parts: parts.clone(),
                                joined,
                                argc: argc as u16,
                                span: *span,
                                pspan: *pspan,
                                recv_home,
                            });
                        }
                    }
                }
                Expr::Field { obj, name, .. } => {
                    // sqlz method form: `mydb.query(sql)` where mydb is a local
                    // (Field, not Path). Same DbQuery treatment as Path form.
                    let is_db_method = matches!(name.as_str(), "query" | "exec");
                    if is_db_method {
                        self.compile_expr(obj);
                        let prev = std::mem::replace(&mut self.in_db_query, true);
                        for a in args {
                            self.compile_expr(a);
                        }
                        self.in_db_query = prev;
                        for (_, val) in named {
                            self.compile_expr(val);
                        }
                        // argc: template + params (+ struct marker).
                        // CallMethod pops `argc` args then pops recv, so
                        // recv is NOT counted here.
                        let nparams = args.first().map(Self::fmt_param_count).unwrap_or(0);
                        let mut argc = 1 + nparams + named.len();
                        if name == "query" && self.db_query_struct(*span).is_some() {
                            self.emit_const(Value::Str(
                                format!("__struct:{}", self.db_query_struct(*span).unwrap()).into(),
                            ));
                            argc += 1;
                        }
                        self.emit(Op::CallMethod {
                            name: name.clone(),
                            argc: argc as u16,
                            span: *span,
                            recv_home: None,
                        });
                        return;
                    }
                    self.compile_expr(obj);
                    for a in args {
                        self.compile_expr(a);
                    }
                    for (_, val) in named {
                        self.compile_expr(val);
                    }
                    // Named args are reordered for the *dynamic* callee, so
                    // they are not eligible for the static native form.
                    let native = if named.is_empty() {
                        self.receiver_type(obj)
                            .and_then(Self::variant_ns)
                            .and_then(|ns| self.variant_method_native(ns, name))
                    } else {
                        None
                    };
                    // Same compile-time proof as the path form, restricted to
                    // identifier receivers: their type comes from the slot
                    // table (or, for a global, its recorded span type), not
                    // from an inferred compound expression.
                    let resolved = if named.is_empty() && matches!(obj.as_ref(), Expr::Ident { .. })
                    {
                        self.resolved_method(self.receiver_type(obj), name)
                    } else {
                        None
                    };
                    match (native, resolved) {
                        (Some(native), _) => self.emit(Op::CallNative {
                            name: native,
                            // Receives the receiver as its first argument;
                            // `CallNative` pops the whole list.
                            argc: (args.len() + 1) as u16,
                            span: *span,
                        }),
                        (None, Some((type_name, joined))) => {
                            // `obj` is an identifier receiver (guaranteed by
                            // `resolved_method` above); copy the mutated
                            // `self` back to its binding so `impl` method
                            // mutations persist.
                            let recv_home = match obj.as_ref() {
                                Expr::Ident { name, .. } => match self.resolve(name) {
                                    Resolved::Slot(slot) => Some(TakeHome::Slot(slot as u16)),
                                    Resolved::Env => Some(TakeHome::Env(name.clone())),
                                    Resolved::State => None,
                                },
                                _ => None,
                            };
                            self.emit(Op::CallPath {
                                parts: vec![type_name, name.clone()],
                                joined,
                                argc: (args.len() + 1) as u16,
                                span: *span,
                                pspan: obj.span(),
                                recv_home,
                            });
                        }
                        (None, None) => self.emit(Op::CallMethod {
                            name: name.clone(),
                            argc: (args.len() + named.len()) as u16,
                            span: *span,
                            recv_home: None,
                        }),
                    }
                }
                _ => {
                    let is_input = matches!(callee.as_ref(), Expr::Ident { name, .. } if name == "input")
                        && args.is_empty()
                        && named.is_empty();
                    let is_range = matches!(callee.as_ref(), Expr::Ident { name, .. } if name == "range")
                        && args.len() + named.len() < 3
                        && named.is_empty();

                    let callee_name = match callee.as_ref() {
                        Expr::Ident { name, .. } => Some(name.as_str()),
                        Expr::Path { parts, .. } => Some(parts[0].as_str()),
                        _ => None,
                    };
                    // Resolve the `func_info` key: bare `Ident` calls use
                    // the short name while keys are namespaced (`g` vs
                    // `main.g`). Exact match first, then a unique
                    // `*.name` suffix (mirrors the AOT owned-fallback).
                    let variadic_print =
                        callee_name.is_some_and(crate::runtime::is_variadic_native);
                    let info_key: Option<String> = if variadic_print {
                        None
                    } else {
                        callee_name.and_then(|cn| {
                            if self.func_info_contains(cn) {
                                Some(cn.to_string())
                            } else {
                                let suffix = format!(".{cn}");
                                let mut hits: Vec<&String> = self
                                    .func_info
                                    .keys()
                                    .filter(|k| k.ends_with(&suffix))
                                    .collect();
                                hits.sort_unstable();
                                hits.dedup();
                                if hits.len() == 1 {
                                    Some(hits[0].clone())
                                } else {
                                    None
                                }
                            }
                        })
                    };
                    let has_named_or_defaults = info_key.as_ref().is_some_and(|k| {
                        !named.is_empty()
                            || self
                                .func_info
                                .get(k)
                                .is_some_and(|fi| fi.has_default.iter().any(|&d| d))
                    });

                    // Bare native dispatch (mirrors the dotted `Expr::Path`
                    // form above): a call to a registered stdlib native
                    // compiles to one `CallNative` instead of `LoadVar` +
                    // `Call`. The generic shape materialises a throwaway
                    // `Value::Native` (name `String` + box) per invocation
                    // and pays the full dynamic call plumbing — argument
                    // buffer round-trip, callee match, `call_value` — while
                    // `CallNative` resolves the registry entry in place.
                    // Any user shadow keeps the generic path (see
                    // `direct_native_call`).
                    let direct_native: Option<String> = if (named.is_empty() || variadic_print)
                        && info_key.is_none()
                        && !is_input
                        && !is_range
                    {
                        match callee.as_ref() {
                            Expr::Ident { name: cname, .. } if self.direct_native_call(cname) => {
                                Some(cname.clone())
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };

                    let argc = if is_input {
                        1
                    } else if is_range {
                        3
                    } else if has_named_or_defaults {
                        info_key
                            .as_ref()
                            .and_then(|k| self.func_info_get(k))
                            .map_or(args.len() + named.len(), |fi| fi.param_names.len())
                    } else {
                        args.len() + named.len()
                    };

                    // Variadic print/println literal fast path: when all
                    // args are string literals, join them at compile time
                    // and emit a single `__zz_io_stdout_write(joined)`
                    // instead of `MakeArray` + `CallNative(__zz_io_print_args)`.
                    // Must run before arg compilation below to avoid stack
                    // pollution from unused compiled args.
                    let is_variadic_print_call = callee_name
                        .is_some_and(|cn| matches!(cn, "print" | "println"))
                        && (args.is_empty() && named.is_empty() || args.len() + named.len() >= 2)
                        && callee_name
                            .is_some_and(|cn| !matches!(self.resolve(cn), Resolved::Slot(_)));
                    if is_variadic_print_call {
                        let all_str_lits = args
                            .iter()
                            .chain(named.iter().map(|(_, v)| v))
                            .all(|a| matches!(a, Expr::Str { .. }));
                        if all_str_lits {
                            let is_println = callee_name.is_some_and(|cn| cn == "println");
                            let joined: String = args
                                .iter()
                                .filter_map(|a| match a {
                                    Expr::Str { value, .. } => Some(value.as_str()),
                                    _ => None,
                                })
                                .collect::<Vec<_>>()
                                .join(" ");
                            let final_str = if is_println {
                                format!("{joined}\n")
                            } else {
                                joined
                            };
                            self.emit_const(Value::Str(final_str.into()));
                            self.emit(Op::CallNative {
                                name: "__zz_io_stdout_write".into(),
                                argc: 1,
                                span: *span,
                            });
                            return;
                        }
                    }

                    // Variadic print/println: unshadowed calls with 0 or
                    // >=2 args expand to `__zz_io_print_args([args],
                    // " ", newline)` at the call site. Do not compile the
                    // callee — call the internal native directly. 1-arg
                    // calls keep going through the pure-ZZ body.
                    let is_variadic_print_call = callee_name
                        .is_some_and(|cn| matches!(cn, "print" | "println"))
                        && (args.is_empty() && named.is_empty() || args.len() + named.len() >= 2)
                        && callee_name
                            .is_some_and(|cn| !matches!(self.resolve(cn), Resolved::Slot(_)));
                    if is_variadic_print_call {
                        for a in args {
                            self.compile_expr(a);
                        }
                        for (_, val) in named {
                            self.compile_expr(val);
                        }
                        let total = args.len() + named.len();
                        self.emit(Op::MakeArray(total as u16));
                        self.emit_const(Value::Str(String::from(" ").into()));
                        self.emit_const(Value::Bool(callee_name.is_some_and(|cn| cn == "println")));
                        self.emit(Op::CallNative {
                            name: "__zz_io_print_args".into(),
                            argc: 3,
                            span: *span,
                        });
                        return;
                    }
                    // Single-argument fast path: `print(v)`/`println(v)`
                    // call `__zz_io_print_one`/`__zz_io_println_one`
                    // directly, skipping the pure-ZZ body's generic
                    // instantiation and the intermediate `Value::Str`.
                    let is_one_arg_print_call = callee_name
                        .is_some_and(|cn| matches!(cn, "print" | "println"))
                        && args.len() == 1
                        && named.is_empty()
                        && callee_name
                            .is_some_and(|cn| !matches!(self.resolve(cn), Resolved::Slot(_)));
                    if is_one_arg_print_call {
                        let is_println = callee_name.is_some_and(|cn| cn == "println");
                        self.compile_expr(&args[0]);
                        self.emit(Op::CallNative {
                            name: if is_println {
                                "__zz_io_println_one".into()
                            } else {
                                "__zz_io_print_one".into()
                            },
                            argc: 1,
                            span: *span,
                        });
                        return;
                    }
                    if direct_native.is_none() {
                        self.compile_expr(callee);
                    }
                    if is_range {
                        if args.len() == 1 {
                            self.emit_const(Value::Int(0));
                            self.compile_expr(&args[0]);
                            self.emit_const(Value::Int(1));
                        } else if args.len() == 2 {
                            self.compile_expr(&args[0]);
                            self.compile_expr(&args[1]);
                            self.emit_const(Value::Int(1));
                        } else {
                            for a in args {
                                self.compile_expr(a);
                            }
                        }
                    } else if variadic_print {
                        for a in args {
                            self.compile_expr(a);
                        }
                        for (_, val) in named {
                            self.compile_expr(val);
                        }
                    } else if has_named_or_defaults {
                        self.compile_reordered_args(info_key.as_deref().unwrap(), args, named);
                    } else {
                        // `len(flat_arr)` on a flat array: emit `FlatLen` instead
                        // of `CallNative("len")`, since the `len` native has no
                        // `Value::FlatArray` arm. Only safe when the argument is a
                        // name known to hold a flat array (empty typed literal
                        // declaration); other `Array`-typed values are boxed at
                        // runtime. Must be checked BEFORE compiling args, because
                        // `FlatLen` reads from a slot directly and does not
                        // consume the compiled argument from the stack.
                        if direct_native.as_deref() == Some("len")
                            && args.len() == 1
                            && flat_array_kind(
                                self.type_of(args[0].span())
                                    .unwrap_or(&zz_checker::Type::Unit),
                            )
                            .is_some()
                        {
                            if let Expr::Ident { name: arr_name, .. } = &args[0] {
                                if self.flat_vars.contains(arr_name) {
                                    if let Some(arr_slot) = self.resolve_expr_slot(&args[0]) {
                                        self.emit(Op::FlatLen {
                                            arr: arr_slot,
                                            span: *span,
                                        });
                                        return;
                                    }
                                }
                            }
                        }
                        for a in args {
                            self.compile_expr(a);
                        }
                    }
                    if is_input {
                        self.emit_const(Value::Str(String::new().into()));
                    }
                    match direct_native {
                        Some(name) => self.emit(Op::CallNative {
                            name,
                            argc: argc as u16,
                            span: *span,
                        }),
                        None => self.emit(Op::Call {
                            argc: argc as u16,
                            span: *span,
                        }),
                    }
                }
            },
            Expr::If {
                cond,
                then,
                els,
                span,
                ..
            } => {
                let pre = self.stack_height;
                // Fast path: `a < b` / `a < N` on local slots -> one fused
                // comparison instead of LoadSlot/LoadSlot/BinOp — the same
                // peephole `while` conditions get. `if` is the shape hot
                // loop guards are written in (`if i < n { ... }`).
                let j = self.emit_cond_jump(cond, *span);
                self.compile_block(then);
                let j2 = self.emit_jump(JumpKind::Always);
                self.patch_jump(j);
                self.stack_height = pre;
                match els {
                    Some(e) => self.compile_expr(e),
                    None => self.emit_const(Value::Unit),
                }
                self.patch_jump(j2);
            }
            Expr::Block(b) => self.compile_block(b),
            Expr::Is { expr, ty, .. } => {
                // Runtime type test: push the value, then replace it with a
                // bool indicating whether its tag matches `ty`.
                self.compile_expr(expr);
                let discriminant = is_ty_discriminant(&ty.kind);
                self.emit(Op::IsType { ty: discriminant });
            }
            Expr::Fmt { parts, .. } => {
                // sqlz context: when this Fmt is the SQL arg of
                // `sqlz.query`/`sqlz.exec`, emit DbQuery
                // so the template and
                // bound values stay separate (prepared-statement binding,
                // never string concatenation). Otherwise normal Concat.
                if self.in_db_query {
                    let mut nparams = 0u16;
                    let mut template = String::new();
                    let mut param_exprs: Vec<&Expr> = Vec::new();
                    for part in parts {
                        match part {
                            FmtPart::Text(t) => template.push_str(t),
                            FmtPart::Expr(e, _) => {
                                nparams += 1;
                                template.push_str(&format!("?{nparams}"));
                                param_exprs.push(e);
                            }
                        }
                    }
                    self.emit_const(Value::Str(template.into()));
                    for e in param_exprs {
                        self.compile_expr(e);
                    }
                    self.emit(Op::DbQuery {
                        nparams,
                        span: expr.span(),
                    });
                    return;
                }
                let mut n = 0u16;
                for part in parts {
                    match part {
                        FmtPart::Text(t) => {
                            self.emit_const(Value::Str(t.clone().into()));
                            n += 1;
                        }
                        FmtPart::Expr(e, Some(spec)) => {
                            self.compile_expr(e);
                            self.emit_const(Value::Str(spec.clone().into()));
                            self.emit(Op::FormatValue(e.span()));
                            n += 1;
                        }
                        FmtPart::Expr(e, None) => {
                            self.compile_expr(e);
                            n += 1;
                        }
                    }
                }
                self.emit(Op::Concat(n));
            }
            Expr::While {
                cond, body, span, ..
            } => {
                self.compile_while(cond, body, *span, false);
            }
            Expr::Array { elems, .. } => {
                // Empty array literals lower to boxed `MakeArray(0)` here.
                // Flat storage is only emitted in `Stmt::Decl` (which also
                // records the name in `flat_vars`); flat arrays cannot live
                // in struct fields, call arguments, return positions, etc.
                for e in elems {
                    self.compile_expr(e);
                }
                self.emit(Op::MakeArray(elems.len() as u16));
            }
            Expr::Tuple { items, .. } => {
                for e in items {
                    self.compile_expr(e);
                }
                self.emit(Op::MakeArray(items.len() as u16));
            }
            Expr::ListComp {
                body,
                var,
                iter,
                filter,
                span,
                ..
            } => {
                let result_slot = self.stack_height;
                self.emit_const(Value::Unit);
                self.emit(Op::MakeArray(0));
                self.emit(Op::StoreSlot(result_slot as u16));
                self.compile_expr(iter);
                let setup_pos = self.chunk.code.len();
                self.emit(Op::ForSetup {
                    exit: 0,
                    header: 0,
                    span: *span,
                    num_vars: 1,
                });
                // Rotated loop (see the `for` site above): the test is
                // emitted last, so the entry and the filter's skip both jump
                // forward to it.
                let entry_pos = self.chunk.code.len();
                self.emit(Op::Jump(0));
                let body_start = self.chunk.code.len();
                let in_env = self.captured.contains(&var.name);
                self.locals.push(Local {
                    name: var.name.clone(),
                    slot: self.stack_height - 1,
                    in_env,
                });
                // vartab entry (see the `for` site above): single var.
                let vartab_slots = vec![if in_env {
                    u16::MAX
                } else {
                    (self.stack_height - 1) as u16
                }];
                // Filter skip, patched to the test once it is emitted.
                let mut skip: Option<usize> = None;
                if let Some(f) = filter {
                    self.compile_expr(f);
                    skip = Some(self.chunk.code.len());
                    self.emit(Op::JumpIfFalse(0));
                }
                self.compile_expr(body);
                self.emit(Op::VecPush {
                    home: TakeHome::Slot(result_slot as u16),
                    span: *span,
                });
                let header = self.emit_for_next(vec![var.name.clone()], in_env, body_start, *span);
                self.patch_jump(header);
                let exit = self.chunk.code.len();
                self.chunk.code[entry_pos] = Op::Jump(header);
                if let Some(pos) = skip {
                    self.chunk.code[pos] = Op::JumpIfFalse(header);
                }
                self.chunk.fornext_slots.push(vartab_slots);
                self.chunk.code[setup_pos] = Op::ForSetup {
                    exit,
                    header,
                    span: *span,
                    num_vars: 1,
                };
                self.locals.pop();
                self.stack_height = result_slot + 1;
            }
            Expr::Dict { entries, .. } => {
                for (k, v) in entries {
                    self.compile_expr(k);
                    self.compile_expr(v);
                }
                self.emit(Op::MakeDict(entries.len() as u16));
            }
            Expr::Field {
                obj,
                name,
                span,
                node_id,
                ..
            } => {
                self.compile_expr(obj);
                // Checker-resolved field slot: emit O(1) GetFieldIdx directly,
                // skipping the type-map walk and runtime field lookup.
                if let Some(zz_checker::Resolution::FieldIndex { index, .. }) =
                    self.resolution(*node_id)
                {
                    self.emit(Op::GetFieldIdx(*index as u16, *span));
                    return;
                }
                // Type-driven fast path: if the receiver is a known struct
                // type, resolve the field index at compile time for O(1) access.
                if let Some(zz_checker::Type::Struct(struct_name, _)) = self.type_of(obj.span()) {
                    if let Some(sig) = self.structs.as_ref().and_then(|s| s.get(struct_name)) {
                        if let Some(idx) = sig.fields.iter().position(|(n, _)| n == name) {
                            self.emit(Op::GetFieldIdx(idx as u16, *span));
                            return;
                        }
                    }
                }
                self.emit(Op::GetField(name.clone(), *span));
            }
            Expr::Range {
                start, end, span, ..
            } => {
                self.compile_expr(start);
                self.compile_expr(end);
                self.emit(Op::MakeRange(*span));
            }
            Expr::StructInit {
                name, fields, span, ..
            } => {
                for (_, v) in fields {
                    self.compile_expr(v);
                }
                self.emit(Op::MakeStruct {
                    name: name.clone(),
                    field_names: fields
                        .iter()
                        .map(|(n, _)| std::sync::Arc::from(n.as_str()))
                        .collect(),
                    span: *span,
                });
            }
            Expr::Index {
                obj, index, span, ..
            } => {
                // Take-restore indexed field reads (#242): O(1) element
                // clone instead of cloning the field array.
                if self.try_emit_get_field_index(obj, index, *span) {
                    return;
                }
                // Flat array read: `arr[k]` where `arr` is known flat (empty
                // typed literal `arr: [int] = []`) and both operands resolve
                // to stack slots. Reads directly from the flat buffer with no
                // per-element refcount bump and no `zz_index_get` dispatch.
                if let Expr::Ident { name: arr_name, .. } = obj.as_ref() {
                    if self.flat_vars.contains(arr_name)
                        && flat_array_kind(
                            self.type_of(obj.span()).unwrap_or(&zz_checker::Type::Unit),
                        )
                        .is_some()
                    {
                        if let (Some(arr_slot), Some(idx_slot)) =
                            (self.resolve_expr_slot(obj), self.resolve_expr_slot(index))
                        {
                            self.emit(Op::FlatGet {
                                arr: arr_slot,
                                idx: idx_slot,
                                span: *span,
                            });
                            return;
                        }
                    }
                }
                self.compile_expr(obj);
                self.compile_expr(index);
                self.emit(Op::IndexOp(*span));
            }
            Expr::Slice {
                obj,
                start,
                end,
                span,
                ..
            } => {
                self.compile_expr(obj);
                match start {
                    Some(e) => self.compile_expr(e),
                    None => self.emit_const(Value::Unit),
                }
                match end {
                    Some(e) => self.compile_expr(e),
                    None => self.emit_const(Value::Unit),
                }
                self.emit(Op::SliceOp(*span));
            }
            Expr::Closure { params, body, .. } => {
                let chunk = self.compile_closure_body(body, params);
                self.emit(Op::MakeClosure {
                    params: params.clone(),
                    chunk,
                    defaults: Vec::new(),
                });
            }
            Expr::Match {
                scrutinee,
                arms,
                span,
                ..
            } => {
                // Save scrutinee in a slot. When arms have guards, each
                // arm reloads from the slot (no push-back on miss). Without
                // guards, the original single-copy approach works.
                let has_guards = arms.iter().any(|a| a.guard.is_some());
                if has_guards {
                    // Arms are exclusive: exactly one body executes, so the
                    // linear walk must not accumulate every arm's result.
                    // Reset to `pre` (scrutinee lives in env now) before
                    // each arm's reload; all arms converge at pre+1.
                    let pre = self.stack_height;
                    self.compile_expr(scrutinee);
                    // Store scrutinee in a temporary variable, then pop
                    // the stack copy (only env copy remains for reload).
                    let tmp_name = format!("__match_scrutinee_{}", self.chunk.code.len());
                    self.emit(Op::DefineVar(tmp_name.clone()));
                    self.emit(Op::Pop);
                    let mut arm_positions = Vec::with_capacity(arms.len());
                    let mut body_jumps = Vec::with_capacity(arms.len());
                    let mut guard_positions: Vec<usize> = Vec::new();
                    for arm in arms {
                        // Exclusive-arm reset (see above): discard the
                        // previous arm's result from the height fiction.
                        self.stack_height = pre;
                        let has_env = pattern_binds(&arm.pat);
                        self.emit(Op::LoadVar(tmp_name.clone(), *span));
                        let pos = self.chunk.code.len();
                        self.emit(Op::MatchArm {
                            pat: arm.pat.clone(),
                            next: 0,
                            has_env,
                            restore: false,
                        });
                        // Compile guard if present
                        if let Some(guard) = &arm.guard {
                            guard_positions.push(pos);
                            self.compile_expr(guard);
                            let guard_pos = self.chunk.code.len();
                            self.emit(Op::MatchGuard {
                                next: 0,
                                has_env: pattern_binds(&arm.pat),
                            });
                            guard_positions.push(guard_pos);
                        }
                        self.compile_expr(&arm.body);
                        if has_env {
                            self.emit(Op::ExitScope);
                        }
                        let j = self.emit_jump(JumpKind::Always);
                        arm_positions.push(pos);
                        body_jumps.push(j);
                    }
                    let error_pos = self.chunk.code.len();
                    self.emit(Op::MatchError(*span));
                    // Patch arm jumps. A pattern miss must reload the
                    // scrutinee: every arm starts with `LoadVar` (at
                    // `pos - 1`), and `MatchArm` pops on test (restore is
                    // false on this path) — jumping straight to the next
                    // `MatchArm` would test a stale stack slot instead.
                    // (Guard misses already target the reload; see below.)
                    for (i, pos) in arm_positions.iter().enumerate() {
                        let next = if i + 1 < arms.len() {
                            arm_positions[i + 1] - 1
                        } else {
                            error_pos
                        };
                        self.chunk.code[*pos] = Op::MatchArm {
                            pat: arms[i].pat.clone(),
                            next,
                            has_env: pattern_binds(&arms[i].pat),
                            restore: false,
                        };
                    }
                    // Patch guard jumps — jump to the LoadVar before the next
                    // arm's MatchArm (arm_positions[i+1] - 1).
                    let mut gi = 0;
                    for (i, arm) in arms.iter().enumerate() {
                        if arm.guard.is_some() {
                            let guard_jmp_pos = guard_positions[gi + 1];
                            let next = if i + 1 < arms.len() {
                                arm_positions[i + 1] - 1 // LoadVar before MatchArm
                            } else {
                                error_pos
                            };
                            self.chunk.code[guard_jmp_pos] = Op::MatchGuard {
                                next,
                                has_env: pattern_binds(&arms[i].pat),
                            };
                            gi += 2;
                        }
                    }
                    for j in body_jumps {
                        self.patch_jump(j);
                    }
                } else {
                    // No guards: original single-copy approach
                    self.compile_expr(scrutinee);
                    let mut arm_positions = Vec::with_capacity(arms.len());
                    let mut body_jumps = Vec::with_capacity(arms.len());
                    for arm in arms {
                        let pos = self.chunk.code.len();
                        let has_env = pattern_binds(&arm.pat);
                        self.emit(Op::MatchArm {
                            pat: arm.pat.clone(),
                            next: 0,
                            has_env,
                            restore: true,
                        });
                        self.compile_expr(&arm.body);
                        if has_env {
                            self.emit(Op::ExitScope);
                        }
                        let j = self.emit_jump(JumpKind::Always);
                        arm_positions.push(pos);
                        body_jumps.push(j);
                    }
                    let error_pos = self.chunk.code.len();
                    self.emit(Op::MatchError(*span));
                    for (i, pos) in arm_positions.iter().enumerate() {
                        let next = if i + 1 < arms.len() {
                            arm_positions[i + 1]
                        } else {
                            error_pos
                        };
                        self.chunk.code[*pos] = Op::MatchArm {
                            pat: arms[i].pat.clone(),
                            next,
                            has_env: pattern_binds(&arms[i].pat),
                            restore: true,
                        };
                    }
                    for j in body_jumps {
                        self.patch_jump(j);
                    }
                }
            }
            Expr::IfLet {
                pat,
                value,
                then,
                els,
                ..
            } => {
                let pre = self.stack_height;
                self.compile_expr(value);
                let has_env = pattern_binds(pat);
                let pos = self.chunk.code.len();
                self.emit(Op::IfLetMatch {
                    pat: pat.clone(),
                    els: 0,
                    has_env,
                });
                self.compile_block(then);
                if has_env {
                    self.emit(Op::ExitScope);
                }
                let j = self.emit_jump(JumpKind::Always);
                let els_pos = self.chunk.code.len();
                // Both paths converge with exactly one value on the stack
                // (the body result, or the else value): the miss path
                // re-pushes the scrutinee before jumping here, so height
                // is pre+1, not pre (the Pop below consumes the pushed
                // scrutinee, and the else arm pushes its own value).
                self.stack_height = pre + 1;
                self.emit(Op::Pop);
                match els {
                    Some(e) => self.compile_expr(e),
                    None => self.emit_const(Value::Unit),
                }
                self.chunk.code[pos] = Op::IfLetMatch {
                    pat: pat.clone(),
                    els: els_pos,
                    has_env,
                };
                self.patch_jump(j);
            }
            Expr::Try { expr, span, .. } => {
                self.compile_expr(expr);
                self.emit(Op::TryOp(*span));
            }
            Expr::Variant {
                name, arg, span, ..
            } => {
                if let Some(a) = arg {
                    self.compile_expr(a);
                }
                self.emit(Op::MakeVariant {
                    name: name.clone(),
                    has_arg: arg.is_some(),
                    span: *span,
                });
            }
        }
    }
}

/// Map a `TyKind` to the `Op::IsType` discriminant used by the VM runtime
/// and the C tag check in the AOT lowerer. Must stay in sync with the
/// `IS_*` constants in `runtime.rs`.
fn is_ty_discriminant(kind: &TyKind) -> u16 {
    match kind {
        TyKind::Int => IS_INT,
        TyKind::Float => IS_FLOAT,
        TyKind::Bool => IS_BOOL,
        TyKind::Str => IS_STR,
        TyKind::Unit => IS_UNIT,
        TyKind::Array(_) => IS_ARRAY,
        TyKind::Dict(_, _) => IS_DICT,
        TyKind::Func(_, _) => IS_FUNC,
        TyKind::Option(_) => IS_OPTION,
        TyKind::Result(_, _) => IS_RESULT,
        TyKind::Tuple(_) => IS_TUPLE,
        // Named types that have a dedicated Value variant / zz_tag.
        TyKind::Named(name, ..) if name == "Range" => IS_RANGE,
        TyKind::Named(name, ..) if name == "Bytes" => IS_BYTES,
        TyKind::Named(name, ..) if name == "Json" => IS_JSON,
        TyKind::Named(name, ..) if name == "Object" => IS_OBJECT,
        TyKind::Named(name, ..) if name == "Chan" => IS_CHAN,
        TyKind::Named(name, ..) if name == "TaskJoin" => IS_TASK_JOIN,
        TyKind::Named(name, ..) if name == "Weak" => IS_WEAK,
        TyKind::Named(name, ..) if name == "Native" => IS_NATIVE,
        TyKind::Named(name, ..) if name == "TcpStream" => IS_TCP_STREAM,
        TyKind::Named(name, ..) if name == "TcpListener" => IS_TCP_LISTENER,
        TyKind::Named(name, ..) if name == "Db" => IS_DB,
        TyKind::Named(name, ..) if name == "HttpServer" => IS_HTTP_SERVER,
        TyKind::Named(name, ..) if name == "HttpRequest" => IS_HTTP_REQUEST,
        TyKind::Named(name, ..) if name == "Response" => IS_RESPONSE,
        TyKind::Named(name, ..) if name == "FlatArray" => IS_FLAT_ARRAY,
        TyKind::Named(name, ..) if name == "Opaque" => IS_OPAQUE,
        // Everything else (Void, Ptr, Union, unknown Named): no runtime tag.
        _ => IS_OBJECT,
    }
}
