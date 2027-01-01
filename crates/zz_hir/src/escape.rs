//! Escape analysis pass.
//!
//! Walks a [`TypedProgram`] and classifies heap-allocating expressions as
//! either **non-escaping** (local scope only — can be arena-allocated) or
//! **escaping** (returned, stored globally, passed across function boundaries
//! — must use ARC).
//!
//! The result is a per-span classification map consumed by the codegen
//! lowerer to decide allocation strategy.

use std::collections::{HashMap, HashSet};

use zz_checker::Type;
use zz_frontend::ast::{Expr, Stmt};
use zz_frontend::span::Span;

use crate::callgraph::TOP;
use crate::TypedProgram;

/// Classification of an allocation site.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AllocClass {
    /// Object lives only within the current loop iteration (or the current
    /// function when no loop is active). Can be bump-allocated on the
    /// innermost loop arena / the function arena and freed in O(1).
    NonEscaping,
    /// Object outlives the enclosing block but not the function: it is
    /// assigned to a binding declared in an outer, non-loop scope. It must
    /// survive any loop reset, so it belongs in the function arena (never
    /// a loop arena), and only when no loop is active around the assignment
    /// (inside a loop we cannot let each iteration's value accumulate, so
    /// those assignments stay `Escaping`).
    NonEscapingOuter,
    /// Object outlives every frame but is immutable/read-only. Placed in
    /// a static data section (`_static_arena`) that lives for the process
    /// lifetime — no ARC refcount overhead on access.
    Static,
    /// Object escapes the current scope (returned, stored in a global,
    /// passed to another function, captured in a closure). Must use
    /// thread-safe ARC.
    Escaping,
}

/// Result of escape analysis: maps expression spans to their allocation
/// classification. Only spans that correspond to heap-allocating expressions
/// are present.
#[derive(Debug, Clone, Default)]
pub struct EscapeResult {
    /// span → allocation classification
    pub classes: HashMap<Span, AllocClass>,
    /// For-loop spans whose body contains at least one non-escaping allocation.
    /// Codegen uses this to inject `zz_arena_reset(&_arena)` at the end of
    /// each iteration, preventing unbounded arena growth in tight loops.
    pub loop_spans: HashSet<Span>,
}

/// Run escape analysis on a typed program.
pub fn analyze(tp: &TypedProgram) -> EscapeResult {
    analyze_with(tp, &HashMap::new())
}

/// Run escape analysis with per-callee read-only parameter masks
/// (`name -> one bool per parameter`, true = the callee never retains it).
/// Produced by the lowerer's per-parameter analysis; names are the same
/// qualified function names used by [`TypedProgram::funcs`].
pub fn analyze_with(tp: &TypedProgram, call_masks: &HashMap<String, Vec<bool>>) -> EscapeResult {
    let mut result = EscapeResult::default();

    // Collect top-level binding names that are globally visible.
    let global_names: HashSet<String> = tp.bindings.keys().cloned().collect();

    // Analyze each reachable function.
    for stmt in tp.stmts() {
        match stmt {
            Stmt::Func {
                name, params, body, ..
            } => {
                let fname = name.join(".");
                let param_names: HashSet<String> =
                    params.iter().map(|p| p.name.name.clone()).collect();
                // Closure-captured bindings outlive the function scope (the
                // environment holds shared cells), so their initializers
                // must be heap-allocated, never arena/stack.
                let captured = crate::capture::captured_in_block(
                    &params
                        .iter()
                        .map(|p| p.name.name.clone())
                        .collect::<Vec<_>>(),
                    body,
                    &global_names,
                );
                let mut ctx = FuncCtx {
                    global_names: &global_names,
                    param_names,
                    func_name: &fname,
                    escaped_names: captured,
                    scopes: vec![Vec::new()],
                    loop_depth: 0,
                    call_masks,
                };
                analyze_block(body, tp, &mut ctx, &mut result);
                // Propagate escaping to initializer expressions of escaped variables.
                propagate_escaped(body, &ctx.escaped_names, tp, ctx.func_name, &mut result);
            }
            other => {
                let mut ctx = FuncCtx {
                    global_names: &global_names,
                    param_names: HashSet::new(),
                    func_name: TOP,
                    escaped_names: HashSet::new(),
                    scopes: vec![Vec::new()],
                    loop_depth: 0,
                    call_masks,
                };
                analyze_stmt(other, tp, &mut ctx, &mut result);
            }
        }
    }

    result
}

/// After the first pass, walk declarations and mark the initializer of any
/// escaped variable as escaping. Recurses into nested blocks (if/while/block
/// expressions) so that a variable declared inside a nested scope and
/// returned from there has its initializer marked escaping too.
fn propagate_escaped(
    block: &crate::Block,
    escaped_names: &HashSet<String>,
    tp: &TypedProgram,
    scope: &str,
    result: &mut EscapeResult,
) {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Decl { name, value, .. } => {
                if escaped_names.contains(&name.name) {
                    mark_escaping_recursive(value, tp, scope, result);
                }
            }
            // Re-assignments matter as much as the declaration: `x := lit;
            // for … { x = lit2 }; return x` classified the loop assignment
            // before the return revealed that `x` escapes. Re-walk every
            // store to an escaped binding now that the set is final.
            Stmt::Assign { target, value, .. } => {
                if let Some(root) = assignment_root_name(target) {
                    if escaped_names.contains(root) {
                        mark_escaping_recursive(value, tp, scope, result);
                    }
                }
            }
            Stmt::CompoundAssign { target, value, .. } => {
                if let Some(root) = assignment_root_name(target) {
                    if escaped_names.contains(root) {
                        mark_escaping_recursive(value, tp, scope, result);
                    }
                }
            }
            Stmt::For { body, .. } => {
                propagate_escaped(body, escaped_names, tp, scope, result);
            }
            Stmt::Expr(e) => match e {
                Expr::If { then, els, .. } => {
                    propagate_escaped(then, escaped_names, tp, scope, result);
                    if let Some(el) = els.as_ref() {
                        propagate_escaped_expr(el, escaped_names, tp, scope, result);
                    }
                }
                Expr::While { body, .. } => {
                    propagate_escaped(body, escaped_names, tp, scope, result);
                }
                Expr::Block(b) => {
                    propagate_escaped(b, escaped_names, tp, scope, result);
                }
                _ => {}
            },
            _ => {}
        }
    }
}

/// Recurses into a single expression that may contain a block body (used
/// for the `else` branch of `if`, which is `Option<Box<Expr>>` rather than
/// a `Block`).
fn propagate_escaped_expr(
    e: &Expr,
    escaped_names: &HashSet<String>,
    tp: &TypedProgram,
    scope: &str,
    result: &mut EscapeResult,
) {
    match e {
        Expr::If { then, els, .. } => {
            propagate_escaped(then, escaped_names, tp, scope, result);
            if let Some(el) = els.as_ref() {
                propagate_escaped_expr(el, escaped_names, tp, scope, result);
            }
        }
        Expr::While { body, .. } => {
            propagate_escaped(body, escaped_names, tp, scope, result);
        }
        Expr::Block(b) => {
            propagate_escaped(b, escaped_names, tp, scope, result);
        }
        _ => {}
    }
}

/// Resolved callee name for mask/signature lookup: a bare identifier or a
/// dotted path. Method-style receivers (`obj.method`) are fields, not paths,
/// and deliberately resolve to `None` (unknown call).
fn callee_key(callee: &Expr) -> Option<String> {
    match callee {
        Expr::Ident { name, .. } => Some(name.clone()),
        Expr::Path { parts, .. } => Some(parts.join(".")),
        _ => None,
    }
}

/// The root binding name of an assignment target: the identifier itself,
/// or the first component of a path (`s.f` / `a[i]`). Used to decide
/// whether a stored value must be treated as escaping.
fn assignment_root_name(target: &Expr) -> Option<&str> {
    match target {
        Expr::Ident { name, .. } => Some(name),
        Expr::Path { parts, .. } => parts.first().map(String::as_str),
        _ => None,
    }
}

/// Declare every binding a destructuring pattern introduces.
fn declare_pattern(p: &zz_frontend::ast::Pattern, ctx: &mut FuncCtx<'_>) {
    use zz_frontend::ast::Pattern;
    match p {
        Pattern::Binding { name, .. } => ctx.declare(&name.name),
        Pattern::Tuple { pats, .. } | Pattern::Or { pats, .. } => {
            for p in pats {
                declare_pattern(p, ctx);
            }
        }
        Pattern::Variant { arg, .. } => {
            if let Some(arg) = arg {
                declare_pattern(arg, ctx);
            }
        }
        Pattern::Wildcard { .. } | Pattern::Literal { .. } => {}
    }
}

/// Classify the value stored into a bare local binding, given the loop
/// depth at which that binding was declared.
///
/// A store to a loop-local binding dies with the iteration, so it can stay
/// in the loop arena. A store to an outer binding would accumulate in the
/// function arena once per iteration — unbounded growth — so inside a loop
/// it stays `Escaping` (heap, released by `zz_assign` each iteration).
/// Outside any loop an outer store is function-lifetime and safe on the
/// function arena.
fn classify_store_to_local(
    name: &str,
    value: &Expr,
    tp: &TypedProgram,
    ctx: &FuncCtx<'_>,
) -> AllocClass {
    let cls = classify_expr(value, tp, ctx);
    if cls == AllocClass::Escaping || cls == AllocClass::Static {
        return cls;
    }
    match ctx.binding_loop_depth(name) {
        Some(depth) if ctx.loop_depth > 0 && depth == ctx.loop_depth => AllocClass::NonEscaping,
        Some(_) if ctx.loop_depth == 0 => AllocClass::NonEscapingOuter,
        // Outer binding written from inside a loop: heap, so each
        // iteration's value is freed when it is replaced.
        Some(_) => AllocClass::Escaping,
        // Not a local we know about: globals/params were handled by the
        // caller; anything else is conservative.
        None => AllocClass::Escaping,
    }
}

/// Per-function analysis context.
struct FuncCtx<'a> {
    global_names: &'a HashSet<String>,
    param_names: HashSet<String>,
    #[allow(dead_code)]
    func_name: &'a str,
    /// Variable names that escape this function scope.
    escaped_names: HashSet<String>,
    /// Lexical scopes, innermost last. Each binding records the loop
    /// nesting depth it was declared at, so an assignment can tell a
    /// loop-local destination (safe in the loop arena) from one that
    /// outlives the iteration (must not land in a reset arena).
    scopes: Vec<Vec<(String, usize)>>,
    /// Number of enclosing `for`/`while` loops at the current point.
    loop_depth: usize,
    /// Per-callee read-only parameter masks (see [`analyze_with`]).
    call_masks: &'a HashMap<String, Vec<bool>>,
}

impl FuncCtx<'_> {
    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    /// Record a binding declared at the current loop depth.
    fn declare(&mut self, name: &str) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.push((name.to_string(), self.loop_depth));
        }
    }

    /// Loop depth at which `name` was declared, innermost binding first.
    fn binding_loop_depth(&self, name: &str) -> Option<usize> {
        for scope in self.scopes.iter().rev() {
            for (n, depth) in scope.iter().rev() {
                if n == name {
                    return Some(*depth);
                }
            }
        }
        None
    }
}

/// Analyze a block's statements. Named functions have no tail value (a
/// value leaves only through `return`, which `analyze_stmt` handles), so
/// every statement is analyzed in discard position.
fn analyze_block_impl(
    block: &crate::Block,
    tp: &TypedProgram,
    ctx: &mut FuncCtx<'_>,
    result: &mut EscapeResult,
) {
    for stmt in &block.stmts {
        analyze_stmt(stmt, tp, ctx, result);
    }
}

fn analyze_block(
    block: &crate::Block,
    tp: &TypedProgram,
    ctx: &mut FuncCtx<'_>,
    result: &mut EscapeResult,
) {
    ctx.push_scope();
    analyze_block_impl(block, tp, ctx, result);
    ctx.pop_scope();
}

fn analyze_stmt(stmt: &Stmt, tp: &TypedProgram, ctx: &mut FuncCtx<'_>, result: &mut EscapeResult) {
    match stmt {
        Stmt::Decl { name, value, .. } => {
            // Top-level bindings live in `zz_global_*` past every frame.
            // Their initializers outlive all frames (#421). If the
            // initializer is an immutable heap-allocating literal (array,
            // dict, string, struct, fmt), classify it as `Static` — placed
            // in the module-level static arena with no ARC overhead.
            // Scalars don't allocate; function calls may have side effects —
            // both stay as classified (`Escaping` for calls, `NonEscaping`
            // for scalars).
            if ctx.func_name == TOP || ctx.global_names.contains(&name.name) {
                let cls = classify_expr(value, tp, ctx);
                let cls = match cls {
                    AllocClass::NonEscaping => match value {
                        Expr::Str { .. }
                        | Expr::Array { .. }
                        | Expr::Dict { .. }
                        | Expr::StructInit { .. }
                        | Expr::Fmt { .. }
                        | Expr::Variant { .. } => AllocClass::Static,
                        _ => cls,
                    },
                    other => other,
                };
                result.classes.insert(value.span(), cls);
                // Also classify sub-expressions within the initializer.
                analyze_expr(value, tp, ctx, result);
            } else {
                let cls = classify_expr(value, tp, ctx);
                result.classes.insert(value.span(), cls);
                // Also classify sub-expressions within the initializer.
                analyze_expr(value, tp, ctx, result);
            }
            // The binding is visible to later statements at this loop depth.
            ctx.declare(&name.name);
        }
        Stmt::Assign { target, value, .. } => {
            // Assignment to a global name = escaping.
            if let Expr::Ident { name, .. } = target {
                if ctx.global_names.contains(name)
                    || ctx.param_names.contains(name)
                    || ctx.escaped_names.contains(name)
                {
                    // Assigning to a param, global, or a variable that
                    // escapes this scope (read after the loop, returned,
                    // passed to a callee): the RHS outlives the iteration
                    // and must not be arena-allocated.
                    mark_escaping_recursive(value, tp, ctx.func_name, result);
                } else {
                    let cls = classify_store_to_local(name, value, tp, ctx);
                    result.classes.insert(value.span(), cls);
                    analyze_expr(value, tp, ctx, result);
                }
            } else if let Some(root) = assignment_root_name(target) {
                // A1/A3: storing into a field/index of a binding whose root
                // lifetime we know (a local binding, not escaped). The
                // stored value shares the root's lifetime, so classify it by
                // the root rather than forcing the heap.
                if ctx.escaped_names.contains(root)
                    || ctx.global_names.contains(root)
                    || ctx.param_names.contains(root)
                {
                    mark_escaping_recursive(value, tp, ctx.func_name, result);
                } else {
                    let cls = classify_store_to_local(root, value, tp, ctx);
                    result.classes.insert(value.span(), cls);
                    analyze_expr(value, tp, ctx, result);
                }
            } else {
                // Assignment to a path whose root we can't resolve —
                // conservative: the RHS escapes.
                mark_escaping_recursive(value, tp, ctx.func_name, result);
            }
        }
        Stmt::CompoundAssign { target, value, .. } => {
            // Same escape behavior as `=`: the target is also read, which
            // never escapes anything the plain assignment wouldn't.
            if let Expr::Ident { name, .. } = target {
                if ctx.global_names.contains(name)
                    || ctx.param_names.contains(name)
                    || ctx.escaped_names.contains(name)
                {
                    mark_escaping_recursive(value, tp, ctx.func_name, result);
                } else {
                    let cls = classify_store_to_local(name, value, tp, ctx);
                    result.classes.insert(value.span(), cls);
                    analyze_expr(value, tp, ctx, result);
                }
            } else if let Some(root) = assignment_root_name(target) {
                if ctx.escaped_names.contains(root)
                    || ctx.global_names.contains(root)
                    || ctx.param_names.contains(root)
                {
                    mark_escaping_recursive(value, tp, ctx.func_name, result);
                } else {
                    let cls = classify_store_to_local(root, value, tp, ctx);
                    result.classes.insert(value.span(), cls);
                    analyze_expr(value, tp, ctx, result);
                }
            } else {
                mark_escaping_recursive(value, tp, ctx.func_name, result);
            }
        }
        Stmt::Destructure { pat, value, .. } => {
            // Destructuring binds several names at once; unlike a single
            // `Decl` we cannot attribute the initializer to one binding
            // (any of them may escape independently). Analyze its
            // sub-expressions and track the bindings, but leave the value
            // itself on the conservative heap path.
            analyze_expr(value, tp, ctx, result);
            declare_pattern(pat, ctx);
        }
        Stmt::Expr(e) => {
            analyze_expr(e, tp, ctx, result);
        }
        Stmt::Return { value: Some(v), .. } => {
            // Returned values always escape.
            mark_escaping_recursive(v, tp, ctx.func_name, result);
            // Track the variable name if it's an identifier.
            match v {
                Expr::Ident { name, .. } => {
                    ctx.escaped_names.insert(name.clone());
                }
                Expr::Path { parts, .. } => {
                    if let Some(first) = parts.first() {
                        ctx.escaped_names.insert(first.clone());
                    }
                }
                _ => {}
            }
        }
        Stmt::Return { value: None, .. } => {}
        Stmt::For {
            vars,
            iter,
            body,
            span,
            ..
        } => {
            // Iter expression escapes (evaluated once).
            let cls = classify_expr(iter, tp, ctx);
            result.classes.insert(iter.span(), cls);
            analyze_expr(iter, tp, ctx, result);
            // Loop body: analyze normally. Allocations that escape the
            // loop (returned, stored in outer scope, passed to functions
            // that retain them) are marked escaping by the normal analysis.
            // The per-iteration arena reset (injected by codegen when
            // loop_spans contains this span) safely frees all arena-
            // allocated objects at the end of each iteration.
            //
            // The loop variables live at the loop's own depth: a store to
            // them dies with the iteration, a store to an outer binding
            // does not.
            ctx.loop_depth += 1;
            ctx.push_scope();
            for v in vars {
                ctx.declare(&v.name);
            }
            analyze_block(body, tp, ctx, result);
            ctx.pop_scope();
            ctx.loop_depth -= 1;
            // If the loop body has any non-scalar allocation, record the
            // loop span so codegen can inject a per-iteration arena reset.
            if has_non_scalar_alloc(body, tp, ctx.func_name) {
                result.loop_spans.insert(*span);
            }
        }
        Stmt::Break { .. } | Stmt::Continue { .. } => {}
        _ => {}
    }
}

fn analyze_expr(e: &Expr, tp: &TypedProgram, ctx: &mut FuncCtx<'_>, result: &mut EscapeResult) {
    match e {
        Expr::Block(b) => analyze_block(b, tp, ctx, result),
        Expr::While {
            cond, body, span, ..
        } => {
            // The condition is evaluated once per iteration; it may itself
            // allocate (e.g., a call returning a string).
            analyze_expr(cond, tp, ctx, result);
            // Loop body: analyzed like a For body. Allocations that escape
            // the loop are marked escaping by the normal analysis; the
            // per-iteration arena reset (injected by codegen when
            // loop_spans contains this span) frees all arena-allocated
            // objects at the end of each iteration.
            ctx.loop_depth += 1;
            analyze_block(body, tp, ctx, result);
            ctx.loop_depth -= 1;
            // If the loop body has any non-scalar allocation, record the
            // loop span so codegen can inject a per-iteration arena reset.
            if has_non_scalar_alloc(body, tp, ctx.func_name) {
                result.loop_spans.insert(*span);
            }
        }
        Expr::If {
            cond, then, els, ..
        } => {
            analyze_expr(cond, tp, ctx, result);
            analyze_block(then, tp, ctx, result);
            if let Some(el) = els {
                analyze_expr(el, tp, ctx, result);
            }
        }
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            // A `readonly` function (via `#[readonly]` decorator) never
            // retains its arguments — arguments don't escape through the
            // callee, so they can stay arena-allocated instead of being
            // forced to ARC heap. Also hardcodes read-only builtins not
            // yet in `tp.funcs`.
            //
            // Beyond the decorator, the lowerer's per-parameter analysis
            // proves individual parameters are never retained (a callee may
            // be read-only at position 0 and storing at position 1). When a
            // mask is available and the call is purely positional, use it
            // per argument; otherwise fall back to the whole-call verdict.
            let callee_name = callee_key(callee);
            let callee_readonly = callee_name
                .as_ref()
                .and_then(|k| tp.funcs.get(k))
                .map(|f| f.readonly)
                .unwrap_or(false);
            let is_read_only_builtin = callee_readonly
                || matches!(
                    callee.as_ref(),
                    Expr::Ident { name, .. }
                        if matches!(
                            name.as_str(),
                            "len" | "std.len" | "vec.len" | "std.vec.len" | "range" | "std.range"
                        )
                );
            let param_mask = if named.is_empty() {
                callee_name
                    .as_ref()
                    .and_then(|k| ctx.call_masks.get(k))
                    .filter(|mask| mask.len() == args.len())
            } else {
                None
            };
            if is_read_only_builtin {
                for a in args {
                    analyze_expr(a, tp, ctx, result);
                }
            } else if let Some(mask) = param_mask {
                for (i, a) in args.iter().enumerate() {
                    if mask[i] {
                        analyze_expr(a, tp, ctx, result);
                    } else {
                        mark_escaping_recursive(a, tp, ctx.func_name, result);
                        if let Expr::Ident { name, .. } = a {
                            ctx.escaped_names.insert(name.clone());
                        }
                    }
                }
            } else {
                for a in args {
                    mark_escaping_recursive(a, tp, ctx.func_name, result);
                    // Track variable name if arg is an identifier.
                    if let Expr::Ident { name, .. } = a {
                        ctx.escaped_names.insert(name.clone());
                    }
                }
            }
        }
        Expr::Binary { left, right, .. } => {
            analyze_expr(left, tp, ctx, result);
            analyze_expr(right, tp, ctx, result);
        }
        Expr::Unary { expr, .. } => analyze_expr(expr, tp, ctx, result),
        Expr::Paren { expr, .. } => analyze_expr(expr, tp, ctx, result),
        Expr::Array { elems, .. } => {
            for elem in elems {
                analyze_expr(elem, tp, ctx, result);
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                analyze_expr(k, tp, ctx, result);
                analyze_expr(v, tp, ctx, result);
            }
        }
        Expr::Fmt { parts, .. } => {
            for part in parts {
                if let zz_frontend::ast::FmtPart::Expr(inner, _) = part {
                    analyze_expr(inner, tp, ctx, result);
                }
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, f) in fields {
                analyze_expr(f, tp, ctx, result);
            }
        }
        Expr::Range { start, end, .. } => {
            analyze_expr(start, tp, ctx, result);
            analyze_expr(end, tp, ctx, result);
        }
        _ => {}
    }
}

/// Classify a single expression's allocation behavior.
fn classify_expr(e: &Expr, tp: &TypedProgram, ctx: &FuncCtx<'_>) -> AllocClass {
    // Scalar types never allocate.
    if let Some(ty) = tp.type_at(ctx.func_name, e.span()) {
        if is_scalar_type(ty) {
            return AllocClass::NonEscaping;
        }
    }

    match e {
        // Literals that allocate heap objects.
        Expr::Str { .. } => AllocClass::NonEscaping,
        Expr::Array { .. } => AllocClass::NonEscaping,
        Expr::Dict { .. } => AllocClass::NonEscaping,
        Expr::StructInit { .. } => AllocClass::NonEscaping,
        Expr::Fmt { .. } => AllocClass::NonEscaping,

        // Variant construction: `.none` or a scalar payload (int/float/bool)
        // needs no refcounted inner, so it may live on the arena. Any other
        // payload keeps the conservative (escaping) heap box.
        Expr::Variant { arg, .. } => match arg {
            None => AllocClass::NonEscaping,
            Some(a) => match tp.type_at(ctx.func_name, a.span()) {
                Some(ty) if is_scalar_type(ty) => AllocClass::NonEscaping,
                _ => AllocClass::Escaping,
            },
        },

        // Identifiers: look up whether it's a param (non-escaping) or global (escaping).
        Expr::Ident { name, .. } => {
            if ctx.global_names.contains(name) {
                AllocClass::Escaping
            } else {
                AllocClass::NonEscaping
            }
        }

        // Function calls always escape (we can't track what the callee does).
        Expr::Call { .. } => AllocClass::Escaping,

        // Block: classify as the last expression's class.
        Expr::Block(b) => {
            if let Some(Stmt::Expr(e)) = b.stmts.last() {
                classify_expr(e, tp, ctx)
            } else {
                AllocClass::NonEscaping
            }
        }

        // If/else: escape if either branch escapes.
        Expr::If { then, els, .. } => {
            let then_cls = classify_block_terminal(then, tp, ctx);
            let els_cls = els
                .as_ref()
                .map(|e| classify_expr(e, tp, ctx))
                .unwrap_or(AllocClass::NonEscaping);
            if then_cls == AllocClass::Escaping || els_cls == AllocClass::Escaping {
                AllocClass::Escaping
            } else {
                AllocClass::NonEscaping
            }
        }

        // Paren/Unary: inherit from inner.
        Expr::Paren { expr, .. } => classify_expr(expr, tp, ctx),
        Expr::Unary { expr, .. } => classify_expr(expr, tp, ctx),

        // Binary: inherit from children. String concatenation copies operand
        // bytes into a fresh result, so the result never retains an operand:
        // an Escaping operand (e.g. the result of `str(i)`) does not make the
        // concat itself Escaping — the concat's lifetime is decided by where
        // it is stored (Decl/Assign store context). NonEscapingOuter operands
        // still force the result to the function arena to avoid dangling at a
        // loop reset. Non-string binaries (e.g. array concat, which may
        // reference operand elements) keep the conservative propagation.
        Expr::Binary {
            op, left, right, ..
        } => {
            let l = classify_expr(left, tp, ctx);
            let r = classify_expr(right, tp, ctx);
            let is_str_concat = matches!(op, zz_frontend::ast::BinOp::Add)
                && (is_str_type(left, tp, ctx) || is_str_type(right, tp, ctx));
            if is_str_concat {
                if l == AllocClass::NonEscapingOuter || r == AllocClass::NonEscapingOuter {
                    AllocClass::NonEscapingOuter
                } else {
                    AllocClass::NonEscaping
                }
            } else if l == AllocClass::Escaping || r == AllocClass::Escaping {
                AllocClass::Escaping
            } else if l == AllocClass::NonEscapingOuter || r == AllocClass::NonEscapingOuter {
                AllocClass::NonEscapingOuter
            } else {
                AllocClass::NonEscaping
            }
        }

        // Non-allocating expressions.
        Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::Path { .. } => {
            AllocClass::NonEscaping
        }

        _ => AllocClass::Escaping, // conservative
    }
}

fn classify_block_terminal(
    block: &crate::Block,
    tp: &TypedProgram,
    ctx: &FuncCtx<'_>,
) -> AllocClass {
    if let Some(Stmt::Expr(e)) = block.stmts.last() {
        classify_expr(e, tp, ctx)
    } else {
        AllocClass::NonEscaping
    }
}

/// Mark all heap-allocating sub-expressions as escaping.
fn mark_escaping_recursive(e: &Expr, tp: &TypedProgram, scope: &str, result: &mut EscapeResult) {
    if let Some(ty) = tp.type_at(scope, e.span()) {
        if !is_scalar_type(ty) {
            result.classes.insert(e.span(), AllocClass::Escaping);
        }
    } else {
        // Unknown type — conservative: mark as escaping if it's a known allocating expr.
        if is_allocating_expr(e) {
            result.classes.insert(e.span(), AllocClass::Escaping);
        }
    }

    // Recurse into sub-expressions.
    match e {
        Expr::Block(b) => {
            for stmt in &b.stmts {
                if let Stmt::Expr(inner) = stmt {
                    mark_escaping_recursive(inner, tp, scope, result);
                }
            }
        }
        Expr::While { cond, body, .. } => {
            mark_escaping_recursive(cond, tp, scope, result);
            for stmt in &body.stmts {
                if let Stmt::Expr(inner) = stmt {
                    mark_escaping_recursive(inner, tp, scope, result);
                }
            }
        }
        Expr::If { then, els, .. } => {
            for stmt in &then.stmts {
                if let Stmt::Expr(inner) = stmt {
                    mark_escaping_recursive(inner, tp, scope, result);
                }
            }
            if let Some(el) = els {
                mark_escaping_recursive(el, tp, scope, result);
            }
        }
        Expr::Binary { left, right, .. } => {
            mark_escaping_recursive(left, tp, scope, result);
            mark_escaping_recursive(right, tp, scope, result);
        }
        Expr::Unary { expr, .. } => mark_escaping_recursive(expr, tp, scope, result),
        Expr::Paren { expr, .. } => mark_escaping_recursive(expr, tp, scope, result),
        Expr::Array { elems, .. } => {
            for elem in elems {
                mark_escaping_recursive(elem, tp, scope, result);
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, f) in fields {
                mark_escaping_recursive(f, tp, scope, result);
            }
        }
        Expr::Fmt { parts, .. } => {
            for part in parts {
                if let zz_frontend::ast::FmtPart::Expr(inner, _) = part {
                    mark_escaping_recursive(inner, tp, scope, result);
                }
            }
        }
        _ => {}
    }
}

/// Check if a block contains any non-scalar allocation (array, dict, struct).
/// Used to decide whether to inject a per-iteration arena reset in a loop.
fn has_non_scalar_alloc(block: &crate::Block, tp: &TypedProgram, scope: &str) -> bool {
    for stmt in &block.stmts {
        if stmt_has_non_scalar_alloc(stmt, tp, scope) {
            return true;
        }
    }
    false
}

fn stmt_has_non_scalar_alloc(stmt: &Stmt, tp: &TypedProgram, scope: &str) -> bool {
    match stmt {
        Stmt::Decl { value, .. } => expr_has_non_scalar_alloc(value, tp, scope),
        Stmt::Expr(e) => expr_has_non_scalar_alloc(e, tp, scope),
        // Assignments (and compound/destructure/defer payloads) allocate
        // exactly like declarations: `s = s + lit` in a loop without this
        // arm never gets a loop arena, and its chained heap temporaries are
        // never released (GB-scale leak on accumulation loops). `Return`
        // values are deliberately excluded: a returned allocation must stay
        // valid past loop exit, which an iteration arena cannot provide.
        Stmt::Assign { value, .. } => expr_has_non_scalar_alloc(value, tp, scope),
        Stmt::CompoundAssign { value, .. } => expr_has_non_scalar_alloc(value, tp, scope),
        Stmt::Destructure { value, .. } => expr_has_non_scalar_alloc(value, tp, scope),
        Stmt::Defer { expr, .. } => expr_has_non_scalar_alloc(expr, tp, scope),
        Stmt::For { body, .. } => has_non_scalar_alloc(body, tp, scope),
        _ => false,
    }
}

fn expr_has_non_scalar_alloc(e: &Expr, tp: &TypedProgram, scope: &str) -> bool {
    if let Some(ty) = tp.type_at(scope, e.span()) {
        if !is_scalar_type(ty) {
            return true;
        }
    }
    match e {
        // Strings and fmt strings allocate heap objects; inside a loop body
        // they are freed each iteration by the injected arena reset, so they
        // count toward `loop_spans` and route to the loop arena.
        Expr::Str { .. } | Expr::Fmt { .. } => true,
        Expr::Array { elems, .. } => elems
            .iter()
            .any(|x| expr_has_non_scalar_alloc(x, tp, scope)),
        Expr::Dict { entries, .. } => entries.iter().any(|(k, v)| {
            expr_has_non_scalar_alloc(k, tp, scope) || expr_has_non_scalar_alloc(v, tp, scope)
        }),
        Expr::StructInit { fields, .. } => fields
            .iter()
            .any(|(_, f)| expr_has_non_scalar_alloc(f, tp, scope)),
        Expr::Call { args, .. } => args.iter().any(|a| expr_has_non_scalar_alloc(a, tp, scope)),
        Expr::Binary { left, right, .. } => {
            expr_has_non_scalar_alloc(left, tp, scope)
                || expr_has_non_scalar_alloc(right, tp, scope)
        }
        Expr::If {
            cond, then, els, ..
        } => {
            expr_has_non_scalar_alloc(cond, tp, scope)
                || has_non_scalar_alloc(then, tp, scope)
                || els
                    .as_ref()
                    .is_some_and(|e| expr_has_non_scalar_alloc(e, tp, scope))
        }
        Expr::While { cond, body, .. } => {
            expr_has_non_scalar_alloc(cond, tp, scope) || has_non_scalar_alloc(body, tp, scope)
        }
        Expr::Block(b) => b
            .stmts
            .iter()
            .any(|s| stmt_has_non_scalar_alloc(s, tp, scope)),
        _ => false,
    }
}

/// Check if a type is scalar (no heap allocation).
fn is_scalar_type(ty: &Type) -> bool {
    matches!(ty, Type::Int | Type::Float | Type::Bool | Type::Unit)
}

/// Check if an expression has type `str`, using the recorded span types.
/// Returns false when the type isn't recorded (conservative: the caller then
/// keeps the default escape propagation).
fn is_str_type(e: &Expr, tp: &TypedProgram, ctx: &FuncCtx<'_>) -> bool {
    tp.type_at(ctx.func_name, e.span())
        .map(|ty| matches!(ty, Type::Str))
        .unwrap_or(false)
}

/// Check if an expression is known to allocate heap memory.
fn is_allocating_expr(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Str { .. }
            | Expr::Array { .. }
            | Expr::Dict { .. }
            | Expr::StructInit { .. }
            | Expr::Fmt { .. }
            | Expr::Call { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn build_tp(src: &str) -> TypedProgram {
        let parsed = zz_frontend::parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        // Seed a minimal stdlib for println plus the `str`/`len` conversions
        // used by the escape-classification tests.
        let mut funcs = HashMap::new();
        let unit = Type::Unit;
        let t_any = Type::Named("T".to_string());
        let t_str = Type::Str;
        let t_int = Type::Int;
        funcs.insert(
            "println".into(),
            crate::FuncSig {
                is_extern: false,
                readonly: false,
                extern_c_symbol: None,
                generics: vec!["T".into()],
                bounds: Vec::new(),
                params: vec![("v".into(), t_any.clone())],
                has_default: vec![false],
                ret: unit,
            },
        );
        funcs.insert(
            "str".into(),
            crate::FuncSig {
                is_extern: false,
                readonly: false,
                extern_c_symbol: None,
                generics: Vec::new(),
                bounds: Vec::new(),
                params: vec![("v".into(), t_any.clone())],
                has_default: vec![false],
                ret: t_str,
            },
        );
        funcs.insert(
            "len".into(),
            crate::FuncSig {
                is_extern: false,
                readonly: false,
                extern_c_symbol: None,
                generics: vec!["T".into()],
                bounds: Vec::new(),
                params: vec![("v".into(), t_any)],
                has_default: vec![false],
                ret: t_int,
            },
        );
        let res = crate::build_program(
            &parsed.program,
            HashMap::new(),
            funcs,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        res.program
    }

    #[test]
    fn local_array_non_escaping() {
        let src = r#"
func main() {
    arr := [1, 2, 3]
    x := 0
    for i in 0..3 {
        x = x + 1
    }
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        // The [1, 2, 3] array literal should be non-escaping (local only,
        // not passed to any function or returned).
        let arr_entries: Vec<_> = result.classes.iter().collect();
        // At least one entry should be NonEscaping (the array literal).
        let has_non_escaping = result
            .classes
            .values()
            .any(|c| *c == AllocClass::NonEscaping);
        assert!(
            has_non_escaping,
            "local array should be NonEscaping, got: {:?}",
            arr_entries
        );
    }

    #[test]
    fn returned_value_escapes() {
        let src = r#"
func make() -> array {
    arr := [1, 2, 3]
    return arr
}
func main() {
    x := make()
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        // The returned arr should be marked escaping.
        let has_escaping = result.classes.values().any(|c| *c == AllocClass::Escaping);
        assert!(has_escaping, "returned value should be marked escaping");
    }

    #[test]
    fn global_array_escapes() {
        // #421: top-level bindings outlive every frame (`zz_global_*`),
        // so their initializers must never lower as stack temporaries.
        // Immutable literals (array, dict, string, struct, fmt) are
        // `Static` (static arena); function calls are `Escaping`.
        let src = "const CBOUNDS = [0, 54, 102, 146]\nfunc main() {\n    println(1)\n}\n";
        let tp = build_tp(src);
        let result = analyze(&tp);
        assert!(
            !result.classes.is_empty(),
            "expected classified initializers, got none"
        );
        for cls in result.classes.values() {
            assert_eq!(
                *cls,
                AllocClass::Static,
                "top-level const array literal should be Static, got: {:?}",
                result.classes
            );
        }
    }

    #[test]
    fn scalar_always_non_escaping() {
        let src = r#"
func main() {
    x := 42
    y := 3.14
    z := true
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        // Scalar allocations should all be NonEscaping.
        for cls in result.classes.values() {
            assert_eq!(
                *cls,
                AllocClass::NonEscaping,
                "scalar should always be NonEscaping"
            );
        }
    }

    #[test]
    fn loop_body_allocations_escaping() {
        let src = r#"
func main() {
    for i in 0..100 {
        s := "hello"
    }
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        // Loop-aware analysis: string allocations inside a loop body are
        // NonEscaping — the per-iteration arena reset frees them each pass,
        // so they never accumulate. The loop's iter expression (`0..100`)
        // is still conservatively Escaping (evaluated once per loop entry).
        let has_non_escaping = result
            .classes
            .values()
            .any(|c| *c == AllocClass::NonEscaping);
        assert!(
            has_non_escaping,
            "loop body string should be NonEscaping (arena-reset per iter), classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn outer_assignment_outside_loop_is_function_lifetime() {
        // `x` is declared in the function scope; the store happens in a
        // nested (non-loop) block. The value outlives that block but not
        // the function: NonEscapingOuter (function arena), never a loop
        // arena that could reset under it.
        let src = r#"
func main() {
    x := [0, 0]
    if true {
        x = [1, 2]
    }
    println(len(x))
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        assert!(
            result
                .classes
                .values()
                .any(|c| *c == AllocClass::NonEscapingOuter),
            "outer-block assignment should be NonEscapingOuter, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn outer_assignment_in_loop_escapes() {
        // Writing an outer binding once per iteration cannot accumulate in
        // the function arena (unbounded growth) and must not land in the
        // loop arena (used after the reset), so it stays heap-allocated.
        let src = r#"
func main() {
    x := [0, 0]
    for i in 0..3 {
        x = [i, i + 1]
    }
    println(len(x))
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        assert!(
            !result
                .classes
                .values()
                .any(|c| *c == AllocClass::NonEscapingOuter),
            "outer assignment inside a loop must not be NonEscapingOuter: {:?}",
            result.classes
        );
        assert!(
            result.classes.values().any(|c| *c == AllocClass::Escaping),
            "outer assignment inside a loop must be Escaping: {:?}",
            result.classes
        );
    }

    #[test]
    fn loop_local_assignment_stays_non_escaping() {
        // Both the declaration and the store are loop-local: each dies with
        // the iteration, so both stay in the loop arena.
        let src = r#"
func main() {
    for i in 0..3 {
        x := [0, 0]
        x = [i, i + 1]
        println(len(x))
    }
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        assert!(
            !result
                .classes
                .values()
                .any(|c| *c == AllocClass::NonEscapingOuter),
            "loop-local stores must not be NonEscapingOuter: {:?}",
            result.classes
        );
        let non_escaping = result
            .classes
            .values()
            .filter(|c| **c == AllocClass::NonEscaping)
            .count();
        assert!(
            non_escaping >= 2,
            "both loop-local literals should be NonEscaping, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn reassigned_then_returned_escapes_every_store() {
        // The return appears after the loop, so the loop store was analyzed
        // before the escape was known. `propagate_escaped` must re-walk the
        // assignment and mark that store escaping too.
        let src = r#"
func make() -> [int] {
    x := [0, 0]
    for i in 0..3 {
        x = [i, i + 1]
    }
    return x
}
func main() {
    a := make()
    println(len(a))
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        assert!(
            result.classes.values().all(|c| *c == AllocClass::Escaping),
            "every store feeding a returned binding must be Escaping: {:?}",
            result.classes
        );
    }

    #[test]
    fn readonly_param_mask_keeps_outer_store_on_arena() {
        // `take` is not decorated `#[readonly]`, but the per-parameter
        // analysis proved it never retains argument 0. The store to `x`
        // must then stay function-lifetime instead of being re-marked
        // escaping by the call.
        let src = r#"
func take(x: [int]) -> int {
    return len(x)
}
func main() {
    x := [0]
    x = [1]
    n := take(x)
    println(n)
}
"#;
        let tp = build_tp(src);
        let mut masks = HashMap::new();
        masks.insert("take".to_string(), vec![true]);
        let result = analyze_with(&tp, &masks);
        let store_at = src.find("[1]").expect("[1] literal") as u32;
        let store_class = result
            .classes
            .iter()
            .find_map(|(span, cls)| (span.start == store_at).then_some(*cls));
        assert_eq!(
            store_class,
            Some(AllocClass::NonEscapingOuter),
            "read-only param mask should keep the outer store function-lifetime, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn string_concat_loop_local_is_non_escaping() {
        // String concat of loop-local literals is NonEscaping: the result
        // dies with the iteration and can be arena-allocated.
        let src = r#"
func main() {
    for i in 0..3 {
        s := "a" + "b"
    }
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        let concat_at = src.find("\"a\" + \"b\"").expect("concat literal") as u32;
        let concat_class = result
            .classes
            .iter()
            .find_map(|(span, cls)| (span.start == concat_at).then_some(*cls));
        assert_eq!(
            concat_class,
            Some(AllocClass::NonEscaping),
            "loop-local string concat should be NonEscaping, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn escape_classifies_string_concat_as_non_escaping() {
        // `str(i)` is a Call, conservatively Escaping on its own, but the
        // concat copies operand bytes into a fresh result, so a loop-local
        // binding stores it on the loop arena (NonEscaping).
        let src = r#"
func main() {
    for i in 0..3 {
        s := "item-" + str(i)
        _ = len(s)
    }
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        let concat_at = src.find("\"item-\" + str(i)").expect("concat") as u32;
        let concat_class = result
            .classes
            .iter()
            .find_map(|(span, cls)| (span.start == concat_at).then_some(*cls));
        assert_eq!(
            concat_class,
            Some(AllocClass::NonEscaping),
            "loop-local string concat with a str(i) operand should be NonEscaping, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn escape_classifies_array_literal_as_non_escaping() {
        // A scalar array literal stored in a loop-local binding is
        // NonEscaping: each iteration's array dies with the iteration.
        let src = r#"
func main() {
    for i in 0..3 {
        a := [i, i + 1]
        _ = len(a)
    }
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        let arr_at = src.find("[i, i + 1]").expect("array literal") as u32;
        let arr_class = result
            .classes
            .iter()
            .find_map(|(span, cls)| (span.start == arr_at).then_some(*cls));
        assert_eq!(
            arr_class,
            Some(AllocClass::NonEscaping),
            "loop-local array literal should be NonEscaping, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn string_concat_outer_is_function_lifetime() {
        // Concat stored to a binding declared outside any loop: the stored
        // value is NonEscapingOuter (function-lifetime, _func_arena), never a
        // resettable loop arena.
        let src = r#"
func main() {
    s := "a"
    s = s + "x"
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        let concat_at = src.find("s + \"x\"").expect("concat") as u32;
        let concat_class = result
            .classes
            .iter()
            .find_map(|(span, cls)| (span.start == concat_at).then_some(*cls));
        assert_eq!(
            concat_class,
            Some(AllocClass::NonEscapingOuter),
            "outer string concat stored to outer binding should be NonEscapingOuter, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn string_concat_with_escaped_operand_escapes() {
        // If either operand escapes, the concat escapes.
        let src = r#"
func main() {
    s := "a"
    t := s + "x"
    return t
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        let concat_at = src.find("s + \"x\"").expect("concat") as u32;
        let concat_class = result
            .classes
            .iter()
            .find_map(|(span, cls)| (span.start == concat_at).then_some(*cls));
        assert_eq!(
            concat_class,
            Some(AllocClass::Escaping),
            "concat feeding a return must be Escaping, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn storing_param_mask_still_escapes() {
        // Same program, but the analysis says the callee may retain the
        // argument: the store that feeds it must go back to the heap.
        let src = r#"
func take(x: [int]) -> int {
    return len(x)
}
func main() {
    x := [0]
    x = [1]
    n := take(x)
    println(n)
}
"#;
        let tp = build_tp(src);
        let mut masks = HashMap::new();
        masks.insert("take".to_string(), vec![false]);
        let result = analyze_with(&tp, &masks);
        let store_at = src.find("[1]").expect("[1] literal") as u32;
        let store_class = result
            .classes
            .iter()
            .find_map(|(span, cls)| (span.start == store_at).then_some(*cls));
        assert_eq!(
            store_class,
            Some(AllocClass::Escaping),
            "a retaining parameter must force the feeding store to the heap, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn field_store_into_outer_binding_is_function_lifetime() {
        // `s` is declared in function scope; storing `s.f` outlives the
        // enclosing block but not the function: NonEscapingOuter (function
        // arena), not a resettable loop arena.
        let src = r#"
func main() {
    s := {f: [0, 0]}
    if true {
        s.f = [1, 2]
    }
    println(len(s.f))
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        assert!(
            result
                .classes
                .values()
                .any(|c| *c == AllocClass::NonEscapingOuter),
            "struct field store to outer binding should be NonEscapingOuter, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn field_store_into_loop_local_stays_non_escaping() {
        // `s` and its field store are both loop-local: die with the
        // iteration, stay in the loop arena.
        let src = r#"
func main() {
    for i in 0..3 {
        s := {f: [0, 0]}
        s.f = [i, i + 1]
        println(len(s.f))
    }
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        let non_escaping = result
            .classes
            .values()
            .filter(|c| **c == AllocClass::NonEscaping)
            .count();
        assert!(
            non_escaping >= 2,
            "loop-local struct literals/field stores should be NonEscaping, classes: {:?}",
            result.classes
        );
        assert!(
            !result
                .classes
                .values()
                .any(|c| *c == AllocClass::NonEscapingOuter),
            "loop-local field stores must not be NonEscapingOuter, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn field_store_into_escaped_binding_escapes() {
        // `s` escapes (returned), so storing into `s.f` must be Escaping,
        // even though the store was analyzed before the return was seen.
        let src = r#"
func make() -> dict {
    s := {f: [0, 0]}
    s.f = [1, 2]
    return s
}
"#;
        let tp = build_tp(src);
        let result = analyze(&tp);
        let store_at = src.find("[1, 2]").expect("[1, 2] literal") as u32;
        let store_class = result
            .classes
            .iter()
            .find_map(|(span, cls)| (span.start == store_at).then_some(*cls));
        assert_eq!(
            store_class,
            Some(AllocClass::Escaping),
            "store to an escaped binding's field must be Escaping, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn readonly_func_args_do_not_escape() {
        // A `#[readonly]` function never retains its arguments, so
        // arguments passed to it stay arena-allocatable instead of being
        // forced to ARC heap.
        let src = r#"
@readonly
func pure_len(arr: array) -> int {
    return 0
}
func main() {
    arr := [1, 2, 3]
    n := pure_len(arr)
}
"#;
        let unit = Type::Unit;
        let t_int = Type::Int;
        let t_array = Type::Array(Box::new(Type::Int));
        let mut funcs = HashMap::new();
        funcs.insert(
            "println".into(),
            crate::FuncSig {
                is_extern: false,
                readonly: false,
                extern_c_symbol: None,
                generics: vec!["T".into()],
                bounds: Vec::new(),
                params: vec![("v".into(), Type::Named("T".to_string()))],
                has_default: vec![false],
                ret: unit,
            },
        );
        funcs.insert(
            "pure_len".into(),
            crate::FuncSig {
                is_extern: false,
                readonly: true,
                extern_c_symbol: None,
                generics: Vec::new(),
                bounds: Vec::new(),
                params: vec![("arr".into(), t_array.clone())],
                has_default: vec![false],
                ret: t_int,
            },
        );
        let parsed = zz_frontend::parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        let res = crate::build_program(
            &parsed.program,
            HashMap::new(),
            funcs,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        let tp = res.program;
        let result = analyze(&tp);
        // The array literal should be NonEscaping because pure_len is readonly.
        let arr_classes: Vec<_> = result
            .classes
            .iter()
            .filter(|(_, c)| **c == AllocClass::NonEscaping)
            .collect();
        assert!(
            !arr_classes.is_empty(),
            "array passed to readonly function should be NonEscaping, classes: {:?}",
            result.classes
        );
    }

    #[test]
    fn top_level_const_static() {
        // Top-level const array literal → Static (not Escaping).
        let src = "const CBOUNDS = [0, 54, 102, 146]\nfunc main() {\n    println(1)\n}\n";
        let tp = build_tp(src);
        let result = analyze(&tp);
        assert!(
            !result.classes.is_empty(),
            "expected classified initializers, got none"
        );
        for cls in result.classes.values() {
            assert_eq!(
                *cls,
                AllocClass::Static,
                "top-level const array literal should be Static, got: {:?}",
                result.classes
            );
        }
    }

    #[test]
    fn top_level_const_call_escapes() {
        // Top-level const initialized with a function call returning a
        // scalar → NonEscaping (no heap allocation, no ARC needed).
        let src =
            "const C = make()\nfunc make() -> int { return 1 }\nfunc main() {\n    println(1)\n}\n";
        let tp = build_tp(src);
        let result = analyze(&tp);
        assert!(
            !result.classes.is_empty(),
            "expected classified initializers, got none"
        );
        let has_non_escaping = result
            .classes
            .values()
            .any(|c| *c == AllocClass::NonEscaping);
        assert!(
            has_non_escaping,
            "top-level const from scalar-returning call should be NonEscaping, classes: {:?}",
            result.classes
        );
        // And nothing should be Escaping (no heap allocation at all).
        let has_escaping = result.classes.values().any(|c| *c == AllocClass::Escaping);
        assert!(!has_escaping, "no heap allocation, nothing should escape");
    }
}
