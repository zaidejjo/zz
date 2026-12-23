//! Core type-checking logic: statements, expressions, patterns.

use zz_checker_core::{Checker, FuncSig, Resolution, UsageUsage, VarData};
use zz_diag_core::{
    error_at, warning_at, DiagKind, ErrorCode, FixIt, LintGroup, LintLevel, Severity,
};
use zz_infer::InferOps;
use zz_scope::ScopeOps;
use zz_sigs::enums::EnumOps;
use zz_span_ast::ast::{
    BinOp, Block, Expr, FmtPart, Ident, Lit, NodeId, Param, Pattern, Stmt, Ty, UnOp,
};
use zz_span_ast::span::Span;
use zz_structs::StructOps;
use zz_suggest::suggest_top3;
use zz_types::Type;
use zz_unify::UnifyError;
use zz_unify::VarOrigin;

use crate::check_stmt::find_union_violation;

/// Expected type for an expression, used to propagate type information
/// downward during checking (expectation propagation).
#[derive(Debug, Clone)]
pub enum Expectation {
    /// No expectation — infer freely.
    None,
    /// The expression is expected to have exactly this type.
    HasType(Type),
    /// A hint about what kind of type is expected (e.g. "numeric",
    /// "comparable"), used for defaulting and suggestions.
    HasTypeLike(String),
}

mod check_call;
mod check_call_args;
mod check_stmt;
pub use check_stmt::check_z0019_in_block;
mod definite_assignment;
mod exhaustive;

/// Cheap static sanity check over the literal SQL text: balanced
/// single/double quotes and parens. Returns an error message when the
/// text is clearly malformed; `None` means "looks plausible".
fn check_sql_static(text: &str) -> Option<String> {
    let mut single = false;
    let mut double = false;
    let mut depth: i32 = 0;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            '(' if !single && !double => depth += 1,
            ')' if !single && !double => {
                depth -= 1;
                if depth < 0 {
                    return Some("unbalanced `)` in SQL string".to_string());
                }
            }
            '-' if !single && !double && chars.peek() == Some(&'-') => {
                // `--` line comment: skip to end of line.
                for c2 in chars.by_ref() {
                    if c2 == '\n' {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    if single {
        return Some("unbalanced `'` in SQL string".to_string());
    }
    if double {
        return Some("unbalanced `\"` in SQL string".to_string());
    }
    if depth != 0 {
        return Some("unbalanced `(` in SQL string".to_string());
    }
    None
}

/// Human wording for the valid index range of a value of length `len`,
/// shared by the checker's static out-of-bounds diagnostics.
fn index_range_hint(len: usize) -> String {
    if len == 0 {
        "the value is empty, so no index is valid (check `len(...)` first)".to_string()
    } else {
        format!(
            "valid indices are 0..={} (or -1..=-{len}, counting from the end)",
            len - 1
        )
    }
}

/// Fold an integer literal expression to a constant i64. Handles int
/// literals, negated literals, and binary add/sub/mul/div/rem of int
/// literals. Returns `None` for anything that can't be folded at check
/// time (leaving the runtime bounds-check to handle it — zero false
/// positives).
fn const_eval_int(expr: &Expr) -> Option<i64> {
    match expr {
        Expr::Int { value, .. } => Some(*value),
        Expr::Unary {
            op: UnOp::Neg,
            expr,
            ..
        } => const_eval_int(expr).and_then(|v| v.checked_neg()),
        Expr::Binary {
            op, left, right, ..
        } => {
            let a = const_eval_int(left)?;
            let b = const_eval_int(right)?;
            match op {
                BinOp::Add => a.checked_add(b),
                BinOp::Sub => a.checked_sub(b),
                BinOp::Mul => a.checked_mul(b),
                BinOp::Div => {
                    if b == 0 {
                        None // div-by-zero handled by check_arith
                    } else {
                        a.checked_div(b)
                    }
                }
                BinOp::Rem => {
                    if b == 0 {
                        None
                    } else {
                        a.checked_rem(b)
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// A method invocation: resolved signature plus receiver, args, and span.
pub struct MethodCall<'a> {
    pub sig: &'a FuncSig,
    pub recv_t: &'a Type,
    /// Embedded-promoted receiver (struct embedding only), if any.
    pub promoted_recv: Option<Type>,
    pub method: &'a str,
    pub args: &'a [Expr],
    pub named: &'a [(Ident, Expr)],
    pub span: Span,
    /// Call-expression node for recording the resolution (synthetic calls use
    /// the default id and record nothing).
    pub node_id: NodeId,
    /// Resolved function key in `Checker::funcs`.
    pub target: Option<&'a str>,
    pub trait_id: Option<&'a str>,
    pub impl_id: Option<&'a str>,
}

/// Every name a pattern binds, in source order (#518).
pub(crate) fn pattern_bindings(pat: &Pattern) -> Vec<(String, Span)> {
    fn walk(pat: &Pattern, out: &mut Vec<(String, Span)>) {
        match pat {
            Pattern::Binding { name, .. } => out.push((name.name.clone(), name.span)),
            Pattern::Tuple { pats, .. } => pats.iter().for_each(|p| walk(p, out)),
            Pattern::Variant { arg, .. } => {
                if let Some(a) = arg {
                    walk(a, out);
                }
            }
            Pattern::Or { pats, .. } => pats.iter().for_each(|p| walk(p, out)),
            Pattern::Wildcard { .. } | Pattern::Literal { .. } => {}
        }
    }
    let mut out = Vec::new();
    walk(pat, &mut out);
    out
}

pub trait TypeCheckOps {
    /// Warn when a `:=` initializer read the binding the declaration shadows
    /// (#518): `x := x + 1` in a loop body re-declares a body-scoped `x` from
    /// the untouched outer value every pass, so the outer binding never
    /// advances while `x = x + 1` does. Only the self-referential shape warns:
    /// shadowing with a fresh value is deliberate and common.
    fn warn_if_shadowed_decl(&mut self, mark: usize, value: &Expr, annotated: bool, is_const: bool);

    /// Warn for destructuring declarations whose initializer read a binding
    /// they shadow (#518). There is no one-token fix — a pattern cannot become
    /// an assignment — so the note points at the two-step split instead.
    fn warn_if_shadowed_destructure(&mut self, mark: usize);

    /// Type-check one statement, dispatching to per-statement helpers in
    /// `check_stmt` module. Returns the statement's value type (`Unit` for
    /// most statements, `Never` for `return`).
    fn check_stmt(&mut self, stmt: &Stmt) -> Type;

    /// Type of an assignment target: a variable, a qualified name, or a
    /// struct field path.
    /// Reject assignment to immutable (`const`) variables. The target
    /// is an `Ident` in plain programs and a `Path` (e.g. `ns.x`) after
    /// the loader namespaces top-level bindings. Shared by `=` and
    /// compound assignment so both reject `const` identically.
    fn reject_const_target(&mut self, target: &Expr);

    /// Check an enum construction `Enum.Variant(args)` where `enum_name`
    /// is the already-canonicalized enum and `variant` the trailing call
    /// path component. Returns the enum type on success.
    fn check_enum_construction(
        &mut self,
        enum_name: &str,
        variant: &str,
        args: &[zz_span_ast::ast::Expr],
        named: &[(zz_span_ast::ast::Ident, zz_span_ast::ast::Expr)],
        span: Span,
    ) -> Option<Type>;

    fn check_func_body(&mut self, stmt: &Stmt, sig: &FuncSig);
    /// Report a missing-return diagnostic with improved diagnostics:
    /// - unit-tail functions (println, match, etc.) get the message only, no fixit.
    /// - annotated non-unit functions that can fall through get error + fixit.
    /// - fixit is withheld for `if` without `else`, match arms, and `let`
    ///   bindings whose name is used later (intentional shadowings).
    fn report_missing_return(&mut self, body: &Block, ret_ty: &Type);
    /// Extract an identifier name from a statement or expression for shadow-checking.
    fn extract_name(stmt: &Stmt) -> Option<String>;
    fn extract_name_from_block(block: &Block) -> Option<String>;
    /// Extract all identifier names from a statement (for shadow checking).
    fn extract_names(stmt: &Stmt) -> Vec<String>;
    fn extract_names_from_block(block: &Block) -> Vec<String>;
    fn block_has_return(block: &Block) -> bool;
    fn stmt_has_return(stmt: &Stmt) -> bool;
    fn expr_has_return(expr: &Expr) -> bool;

    fn check_assign_target(&mut self, target: &Expr) -> Type;

    /// Element type of a tuple index, shared by reads and writes.
    /// Tuples index like arrays at runtime (AOT lowers them to arrays;
    /// the VM stores them as `Tuple`), but the element type depends on
    /// the position, so only integer literals type-check — negative
    /// literals count from the end like arrays. Anything else should
    /// destructure: `(a, b) := t`.
    fn check_tuple_index(&mut self, elems: &[Type], index: &Expr) -> Type;

    /// A constant index into an array *literal* is decidable at check time:
    /// report the out-of-bounds before the program runs (the runtime would
    /// trap on it anyway), with the valid range as the hint.
    fn check_literal_array_index(&mut self, len: usize, index: &Expr);

    /// Whether a loop body can leave through a `break` that targets this
    /// loop. Nested loops capture their own breaks, so they are not
    /// descended into.
    fn block_has_break(block: &Block) -> bool;

    fn expr_has_break(expr: &Expr) -> bool;

    fn check_block(&mut self, block: &Block) -> Type;

    /// Check a block whose value is discarded (loop bodies): tail
    /// expressions are discards, so must-use warnings apply to them.
    fn check_block_discarded(&mut self, block: &Block) -> Type;

    /// Check a named function body: its tail expression is **discarded**.
    /// A named function yields a value only through `return`; block
    /// expressions and closures keep their tail-value semantics
    /// (`check_fn_body_block`'s old behaviour). Discarding the tail also
    /// gives `Result`/`Option` tails the must-use warning they deserve.
    fn check_named_fn_body(&mut self, block: &Block) -> Type;

    /// Sherlock: warn when a value-position expression discards a
    /// `Result`/`Option`. Structural expressions (if/match/blocks) flow
    /// from their inner statements, which are checked on their own.
    /// Tail exemption lives with the caller: only `Stmt::Expr` tails
    /// are block values (`defer` tails are not — its value is `unit`).
    fn warn_if_discarded(&mut self, e: &Expr, t: &Type);

    /// Check an expression, recording its resolved type keyed by scoped key
    /// so the HIR could bindings can be built deterministically afterward.
    /// The key pairs the span with the enclosing top-level item: bare spans
    /// repeat across modules (offsets restart at 0 per file).
    /// Resolve a named-function value type (`p1.greet` from using a bare
    /// function name as a value) to its `Func` type so it unifies with
    /// func-typed positions like struct fields (#385). Generic functions
    /// stay `Named` (using one as a value errors at lookup).
    fn resolve_fn_value(&mut self, t: Type) -> Type;

    fn check_expr(&mut self, e: &Expr) -> Type;

    fn check_expr_impl(&mut self, e: &Expr) -> Type;

    /// Check an expression with a downward type expectation. The inferred
    /// type is unified with the expectation when one is present, producing
    /// a precise mismatch diagnostic at both ends.
    /// `expected_span` is where the expected type was declared (e.g. the
    /// annotation span for `x: int = ...`), used for the secondary label.
    fn check_expr_expect(
        &mut self,
        e: &Expr,
        exp: &Expectation,
        expected_span: Option<Span>,
    ) -> Type;

    fn check_unary(&mut self, op: UnOp, expr: &Expr, span: Span) -> Type;

    fn check_binary(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> Type;

    /// Bitwise operators are strictly `(int, int) -> int`. Unlike
    /// [`Self::check_arith`] there is no float promotion, no string
    /// overload, and no generic `Num` path — a float bit-pattern op is
    /// almost always a bug, so it is a hard error with a cast hint.
    fn check_bitwise(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> Type;

    fn check_arith(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> Type;

    /// Type-check array concatenation `[T] + [U]`: element types must match
    /// exactly, or one side can be unified with the other.
    fn check_array_concat(&mut self, a: &Type, b: &Type, span: Span) -> Type;

    /// Record arithmetic usage for operands so the deferred Z0071 hint can
    /// suggest a concrete type.
    fn record_arith_usage(&mut self, left: &Expr, right: &Expr);

    /// True when a `head.method(args)` call must be read as a method call
    /// even though `head.method` also names a seeded free function: the
    /// head is a genuine local value, the direct reading is already
    /// impossible (fewer args than its minimum), and the method reading
    /// fits with a receiver type matching the first parameter. Because
    /// diversion requires the direct reading to fail, previously-passing
    /// programs are untouched by construction.
    ///
    /// Motivating case: `db.exec(sql)` with a *local* `db` must not match
    /// the seeded `db.exec` free function at full arity (which rejects
    /// the receiver-implicit form); a top-level `db` instead resolves
    /// through the module-namespace path and is unaffected, as are all
    /// qualified module calls (their heads never live in value scope).
    fn method_shadow_call(&mut self, callee: &Expr, args: &[Expr], named: &[(Ident, Expr)])
        -> bool;

    /// True when a named receiver type carries its own `impl` method
    /// called `method`. `impl W { func get(self) }` registers `W.get`, so
    /// this is the dot-call form's own definition: it outranks a
    /// same-named receiver-implicit free function (`get(w)`), which keeps
    /// dot syntax from silently binding the free function and leaving the
    /// method unreachable (#500). The free function stays callable by
    /// name, so neither form is lost.
    fn receiver_impl_method(&self, recv: &Type, method: &str) -> bool;

    /// Table-driven removed/renamed stdlib API check (see [`REMOVED_APIS`]).
    fn check_removed_api(
        &mut self,
        name: &str,
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
    ) -> Option<Type>;

    fn check_call(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
        node_id: NodeId,
    ) -> Type;

    /// Handle a `Field` callee (`obj.method(...)`): resolve the method
    /// signature against the receiver's type and delegate to
    /// `check_method_call`. Returns `Some(type)` if dispatched, `None`
    /// to fall through to direct-name handling.
    fn check_call_field_callee(
        &mut self,
        obj: &Expr,
        method: String,
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
        node_id: NodeId,
    ) -> Option<Type>;

    /// Handle `print`/`println` builtin calls. Returns `Some(Unit)` if
    /// `name` is a print builtin and no local shadows it, `None` otherwise.
    fn check_call_print_builtin(
        &mut self,
        name: &str,
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
        node_id: NodeId,
    ) -> Option<Type>;

    /// Resolve a method signature for a typed receiver by looking up
    /// `TypeName.method` in the stdlib table.
    fn resolve_method_sig(&self, recv_t: &Type, method: &str) -> Option<FuncSig>;

    /// Check that the given positional and named arguments match the parameter
    /// types.  `has_default` indicates which trailing parameters have defaults;
    /// callers may omit those.
    fn check_method_call(&mut self, call: &MethodCall<'_>) -> Type;

    /// Short display name for call diagnostics: `math.sin` → `sin`.
    fn short_name(name: &str) -> &str;

    /// Sherlock notes for an argument/parameter mismatch: name the
    /// parameter and its expected type so the error points at the fix,
    /// not just the conflict. Placeholder names (`_0`, from `func`
    /// values) still show the type.
    fn param_mismatch_notes(param_names: &[String], ps: &[Type], i: usize) -> Vec<String>;

    #[allow(clippy::too_many_arguments)]
    fn check_args_against(
        &mut self,
        callee: Option<&str>,
        param_names: &[String],
        ps: &[Type],
        has_default: &[bool],
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
    );

    /// Compile-time SQL verification for `db.query(sql)` / `db.exec(sql)`.
    ///
    /// The SQL arg is normally an interpolated string (`Fmt`): static text
    /// segments stay in the prepared statement, `{expr}` segments become
    /// `?N` bound parameters. This check ensures every bound expr is a
    /// bindable scalar (int/float/str/bool) and rejects format specs
    /// (`{x:.2f}` would render client-side, breaking parameterization).
    /// Static text is scanned for balanced quotes/parens as a cheap
    /// syntax sanity check; full schema verification happens at runtime
    /// against the live connection.
    fn verify_sql_params(&mut self, sql_arg: &Expr, span: Span);

    /// `expected_params`: when a closure is passed to a function with a
    /// known signature, the caller can provide the expected parameter types
    /// here. For each unannotated param, if an expected type exists, the
    /// fresh var is unified with it *before* checking the body — so the
    /// body sees known param types and can resolve method calls (e.g.
    /// `tx.exec(...)` when `tx: Db`).
    fn check_closure(
        &mut self,
        params: &[Param],
        ret_ty: Option<&Ty>,
        body: &Expr,
        _span: Span,
        expected_params: Option<&[Type]>,
    ) -> Type;

    /// Innermost span of a match-guard subexpression the native backend
    /// cannot lower (`None` when the whole guard is in the scalar subset:
    /// idents, paths, int/float/bool literals, and binary/unary/paren
    /// combinations). Native guard lowering folds anything else to a
    /// constant while the VM evaluates it fully — a silent engine
    /// divergence the caller turns into a loud check-time error.
    fn native_unsupported_guard(e: &Expr) -> Option<Span>;

    fn check_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[zz_span_ast::ast::MatchArm],
        span: Span,
    ) -> Type;

    fn check_try(&mut self, expr: &Expr, span: Span) -> Type;

    /// True when an expression tree contains a `Try` (`?` / `try`) node.
    fn expr_contains_try(e: &Expr) -> bool;

    fn stmt_contains_try(s: &Stmt) -> bool;

    /// Find conversion impl spans from `from` to `to`.
    /// Checks the local `convert_impls` registry plus seeded `ext_methods` /
    /// `funcs` (cross-module `convert_to_` methods) so multi-file programs work.
    fn find_converts(&self, from: &Type, to: &Type) -> Vec<Option<Span>>;

    fn bind_pattern(&mut self, pat: &Pattern, ty: &Type);
    /// Bind a `.Variant` pattern: constrains the scrutinee type, then binds payload names.
    fn bind_pattern_variant(
        &mut self,
        name: &str,
        arg: &Option<Box<Pattern>>,
        span: Span,
        ty: &Type,
    );

    /// Handle `.Variant` pattern on an enum scrutinee.
    fn bind_pattern_variant_enum(
        &mut self,
        ename: &str,
        vname: &str,
        eargs: &[Type],
        arg: &Option<Box<Pattern>>,
        span: Span,
    ) -> Option<(Pattern, Type)>;

    /// Handle `.some(x)` pattern: binds payload name to Option's inner type.
    fn bind_pattern_variant_option(
        &mut self,
        inner: &Type,
        arg: &Option<Box<Pattern>>,
        span: Span,
    ) -> Option<(Pattern, Type)>;

    /// Handle `.none` pattern: rejects any argument.
    fn bind_pattern_variant_none(
        &mut self,
        arg: &Option<Box<Pattern>>,
        span: Span,
    ) -> Option<(Pattern, Type)>;

    fn check_exhaustive(&mut self, st: &Type, arms: &[zz_span_ast::ast::MatchArm], span: Span);

    /// Compute the complement type: `original` minus `narrowed`. Used for
    // else-branch narrowing: `if x is T` where `x: Union(int, str)` narrows
    // `x` to `str` in the else branch. Returns `Never` when nothing remains
    // (the else-branch is provably unreachable). For non-union types, returns
    // `original` unchanged since we can't meaningfully subtract a type from
    // a non-union.
    fn negate_type(original: &Type, narrowed: &Type) -> Type;
}

impl TypeCheckOps for Checker {
    // --- statements -------------------------------------------------------

    /// Warn when a `:=` initializer read the binding the declaration shadows
    /// (#518): `x := x + 1` in a loop body re-declares a body-scoped `x` from
    /// the untouched outer value every pass, so the outer binding never
    /// advances while `x = x + 1` does. Only the self-referential shape warns:
    /// shadowing with a fresh value is deliberate and common.
    fn warn_if_shadowed_decl(
        &mut self,
        mark: usize,
        value: &Expr,
        annotated: bool,
        is_const: bool,
    ) {
        let Some(probe) = self.finish_shadow_probes(mark).pop() else {
            return;
        };
        let name = probe.name;
        let mut diag = DiagKind::ShadowDeclaration {
            name: name.clone(),
            span: probe.span,
            custom_message: Some(format!(
                "`{name} := …` shadows the outer `{name}` — the outer binding keeps its value"
            )),
        }
        .into_raw();
        diag = diag.with_note(format!(
            "the declaration is scoped to the surrounding block; each pass re-reads the outer value — `{name} = …` updates it instead"
        ));
        // `x := x + 1` → `x = x + 1` is a one-token fix. A `const` binding and
        // an annotated declaration have no assignment form, so they keep only
        // the note.
        if !is_const && !annotated {
            diag = diag.with_fixit(FixIt::safe(
                Span::new(probe.span.end, value.span().start),
                " = ",
                "assign the outer binding",
            ));
        }
        self.errors.push(diag);
    }

    /// Warn for destructuring declarations whose initializer read a binding
    /// they shadow (#518). There is no one-token fix — a pattern cannot become
    /// an assignment — so the note points at the two-step split instead.
    fn warn_if_shadowed_destructure(&mut self, mark: usize) {
        for probe in self.finish_shadow_probes(mark) {
            let name = probe.name;
            let mut diag = DiagKind::ShadowDeclaration {
                name: name.clone(),
                span: probe.span,
                custom_message: Some(format!(
                    "`{name} := …` shadows the outer `{name}` — the outer binding keeps its value"
                )),
            }
            .into_raw();
            diag = diag.with_note(format!(
                "destructuring binds fresh names in this block: keep the result (`p := …`) and assign the outer binding separately (`{name} = p[1]`)"
            ));
            self.errors.push(diag);
        }
    }

    fn check_stmt(&mut self, stmt: &Stmt) -> Type {
        check_stmt::check_stmt(self, stmt)
    }

    /// Type of an assignment target: a variable, a qualified name, or a
    /// struct field path.
    /// Reject assignment to immutable (`const`) variables. The target
    /// is an `Ident` in plain programs and a `Path` (e.g. `ns.x`) after
    /// the loader namespaces top-level bindings. Shared by `=` and
    /// compound assignment so both reject `const` identically.
    fn reject_const_target(&mut self, target: &Expr) {
        let tname: Option<String> = match target {
            Expr::Ident { name, .. } => Some(name.clone()),
            Expr::Path { parts, .. } => Some(parts.join(".")),
            _ => None,
        };
        if let Some(tname) = tname {
            if let Some(def_span) = self.lookup_const_span(&tname) {
                let display = Self::display_name(&tname);
                let mut diag = DiagKind::CannotAssignToImmutable {
                    name: display.to_string(),
                    span: target.span(),
                    custom_message: Some(format!(
                        "cannot assign to immutable variable `{}`",
                        display
                    )),
                }
                .into_raw();
                diag.span = Some(target.span());
                diag = diag
                    .with_secondary(zz_diag_core::SecondaryLabel {
                        span: def_span,
                        message: "variable defined as immutable here".to_string(),
                    })
                    .with_note(format!(
                        "hint: remove `const` to make `{}` mutable",
                        display
                    ));
                self.errors.push(diag);
            }
        }
    }

    fn check_assign_target(&mut self, target: &Expr) -> Type {
        match target {
            Expr::Ident { name, span, .. } => self.lookup(name, *span),
            Expr::Path { parts, span, .. } => self.lookup_path(parts, *span),
            Expr::Field {
                obj, name, span, ..
            } => {
                let ot = self.check_expr(obj);
                let ot = self.unifier.resolve(&ot);
                match ot {
                    Type::Struct(sname, args) => {
                        self.struct_field_access(&sname, &args, name, *span)
                    }
                    Type::Dict(k, v) => {
                        // Dict field access: req.body returns the value type
                        if let Err(e) = self.unifier.unify(&Type::Str, &k) {
                            self.report_mismatch(e, *span);
                        }
                        *v
                    }
                    other => {
                        let mut diag = DiagKind::CannotAssignToFieldOfNonStruct {
                            field: name.to_string(),
                            ty: format!("{other}"),
                            span: *span,
                            custom_message: Some(format!(
                                "cannot assign to field `{name}` of a value of type `{other}`"
                            )),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                }
            }
            Expr::Index {
                obj, index, span, ..
            } => {
                let ot = self.check_expr(obj);
                let ot = self.unifier.resolve(&ot);
                let it = self.check_expr(index);
                match ot {
                    Type::Array(elem) => {
                        self.ensure_int(it, index.span());
                        if let Expr::Array { elems, .. } = obj.as_ref() {
                            self.check_literal_array_index(elems.len(), index);
                        }
                        *elem
                    }
                    Type::Dict(k, v) => {
                        if let Err(e) = self.unifier.unify(&it, &k) {
                            self.report_mismatch(e, index.span());
                        }
                        *v
                    }
                    Type::Str => {
                        let mut diag = DiagKind::IndexOnIncompatibleType {
                            ty: "str".into(),
                            span: *span,
                            custom_message: Some("cannot assign to an index of a string".into()),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        diag = diag.with_note(
                            "strings are not index-assignable; use an array or convert with `.to_string()`",
                        );
                        self.errors.push(diag);
                        Type::Unit
                    }
                    Type::Tuple(elems) => self.check_tuple_index(&elems, index),
                    Type::Bytes => {
                        let mut diag = DiagKind::IndexOnIncompatibleType {
                            ty: "bytes".into(),
                            span: *span,
                            custom_message: Some("cannot assign to an index of bytes".into()),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        diag = diag.with_note("bytes are not index-assignable; use an array");
                        self.errors.push(diag);
                        Type::Unit
                    }
                    Type::Var(_) => {
                        let mut diag = DiagKind::IndexOnIncompatibleType {
                            ty: "<inferred>".into(),
                            span: *span,
                            custom_message: Some(
                                "cannot assign to an index of a value whose type could not be inferred"
                                    .into(),
                            ),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                    other => {
                        let mut diag = DiagKind::IndexOnIncompatibleType {
                            ty: format!("{other}"),
                            span: *span,
                            custom_message: Some(format!(
                                "cannot assign to an index of a value of type `{other}`"
                            )),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                }
            }
            other => {
                let mut diag = DiagKind::IndexOnIncompatibleType {
                    ty: format!("{other:?}"),
                    span: other.span(),
                    custom_message: Some("cannot assign to this expression".to_string()),
                }
                .into_raw();
                diag.span = Some(other.span());
                self.errors.push(diag);
                Type::Unit
            }
        }
    }

    /// Element type of a tuple index, shared by reads and writes.
    /// Tuples index like arrays at runtime (AOT lowers them to arrays;
    /// the VM stores them as `Tuple`), but the element type depends on
    /// the position, so only integer literals type-check — negative
    /// literals count from the end like arrays. Anything else should
    /// destructure: `(a, b) := t`.
    fn check_tuple_index(&mut self, elems: &[Type], index: &Expr) -> Type {
        let n = elems.len();
        let (pos, oob_err): (Option<usize>, Option<DiagKind>) = match index {
            Expr::Int { value, .. } if *value >= 0 => (Some(*value as usize), None),
            // Negative int literal: count from the end (`t[-1]` is last element).
            Expr::Int { value, .. } => {
                let idx = value.unsigned_abs() as usize;
                match n.checked_sub(idx) {
                    Some(pos) => (Some(pos), None),
                    None => (
                        None,
                        Some(DiagKind::IndexOnIncompatibleType {
                            ty: "tuple".into(),
                            span: index.span(),
                            custom_message: Some(format!(
                                "tuple index {value} out of bounds for length {}
                                 hint: valid indices are 0..={} (or -1..=-{})",
                                n,
                                n - 1,
                                n
                            )),
                        }),
                    ),
                }
            }
            Expr::Unary { op, expr, .. } if *op == UnOp::Neg => match expr.as_ref() {
                Expr::Int { value: 0, .. } => (Some(0), None),
                Expr::Int { value, .. } => match n.checked_sub(*value as usize) {
                    Some(pos) => (Some(pos), None),
                    None => (
                        None,
                        Some(DiagKind::IndexOnIncompatibleType {
                            ty: "tuple".into(),
                            span: index.span(),
                            custom_message: Some(format!(
                                "tuple index -{value} out of bounds for length {}
                                 hint: valid indices are 0..={} (or -1..=-{})",
                                n,
                                n - 1,
                                n
                            )),
                        }),
                    ),
                },
                _ => (
                    None,
                    Some(DiagKind::IndexOnIncompatibleType {
                        ty: "tuple".into(),
                        span: index.span(),
                        custom_message: Some(
                            "tuple index must be an integer literal\n\
                             hint: destructure with `(a, b) := t` for dynamic access"
                                .into(),
                        ),
                    }),
                ),
            },
            _ => (
                None,
                Some(DiagKind::IndexOnIncompatibleType {
                    ty: "tuple".into(),
                    span: index.span(),
                    custom_message: Some(
                        "tuple index must be an integer literal\n\
                         hint: destructure with `(a, b) := t` for dynamic access"
                            .into(),
                    ),
                }),
            ),
        };
        match pos {
            Some(i) if i < n => elems[i].clone(),
            Some(i) => {
                // Out of bounds positive index.
                let mut diag = DiagKind::IndexOnIncompatibleType {
                    ty: "tuple".into(),
                    span: index.span(),
                    custom_message: Some(format!(
                        "tuple index {i} out of bounds for length {}
                         hint: valid indices are 0..={} (or -1..=-{})",
                        n,
                        n - 1,
                        n
                    )),
                }
                .into_raw();
                diag.span = Some(index.span());
                self.errors.push(diag);
                Type::Error
            }
            None => {
                if let Some(diag_kind) = oob_err {
                    let mut diag = diag_kind.into_raw();
                    diag.span = Some(index.span());
                    self.errors.push(diag);
                } else {
                    let mut diag = DiagKind::IndexOnIncompatibleType {
                        ty: "tuple".into(),
                        span: index.span(),
                        custom_message: Some(
                            "tuple index must be an integer literal\n\
                             hint: destructure with `(a, b) := t` for dynamic access"
                                .into(),
                        ),
                    }
                    .into_raw();
                    diag.span = Some(index.span());
                    self.errors.push(diag);
                }
                Type::Error
            }
        }
    }
    /// A constant index into an array *literal* is decidable at check time:
    /// report the out-of-bounds before the program runs (the runtime would
    /// trap on it anyway), with the valid range as the hint.
    fn check_literal_array_index(&mut self, len: usize, index: &Expr) {
        let raw: i64 = match const_eval_int(index) {
            Some(v) => v,
            None => return,
        };
        let in_bounds = if raw < 0 {
            (len as i64).checked_add(raw).is_some_and(|i| i >= 0)
        } else {
            (raw as u64) < len as u64
        };
        if in_bounds {
            return;
        }
        let mut diag = DiagKind::IndexOutOfBounds {
            span: index.span(),
            custom_message: Some(format!(
                "index {raw} out of bounds for length {len} hint: {}",
                index_range_hint(len)
            )),
        }
        .into_raw();
        diag.span = Some(index.span());
        self.errors.push(diag);
    }

    /// Whether a loop body can leave through a `break` that targets this
    /// loop. Nested loops capture their own breaks, so they are not
    /// descended into.
    fn block_has_break(block: &Block) -> bool {
        block.stmts.iter().any(|stmt| match stmt {
            Stmt::Break { .. } => true,
            Stmt::Expr(expr) => Self::expr_has_break(expr),
            _ => false,
        })
    }

    fn expr_has_break(expr: &Expr) -> bool {
        match expr {
            Expr::Break { .. } => true,
            Expr::If { then, els, .. } | Expr::IfLet { then, els, .. } => {
                Self::block_has_break(then)
                    || els
                        .as_ref()
                        .is_some_and(|e| Self::expr_has_break(e.as_ref()))
            }
            Expr::Match { arms, .. } => arms.iter().any(|arm| Self::expr_has_break(&arm.body)),
            Expr::Block(block) => Self::block_has_break(block),
            // A nested `while` owns its breaks; no other expression can
            // carry a `break` bound to the enclosing loop.
            Expr::While { .. } => false,
            _ => false,
        }
    }

    fn check_block(&mut self, block: &Block) -> Type {
        self.push_scope();
        let mut result = Type::Unit;
        // Sherlock: code after a diverging statement (`return`/`break`/
        // `continue`, or an if/match that diverges on every path) never
        // runs — warn once per statement instead of checking dead code
        // into confusing cascades.
        let mut diverged: Option<&'static str> = None;
        let last = block.stmts.len().saturating_sub(1);
        for (i, stmt) in block.stmts.iter().enumerate() {
            if let Some(how) = diverged {
                let mut diag = DiagKind::UnreachableCode {
                    span: stmt.span(),
                    custom_message: Some(format!("unreachable code after diverging {how}")),
                }
                .into_raw();
                diag.span = Some(stmt.span());
                diag = diag.with_severity(Severity::Warning);
                self.errors.push(diag);
            }
            // The tail expression is the block's value — unless the
            // block itself is discarded (loop bodies) or top-level code.
            let outer_tail_is_value = self.tail_is_value;
            let prev_tail =
                std::mem::replace(&mut self.tail_is_value, (i == last) && outer_tail_is_value);
            result = self.check_stmt(stmt);
            self.tail_is_value = prev_tail;
            // A bare `return` types as `unit` (not `Never`), so track
            // syntactic divergence too — it still never falls through.
            let syntactic = matches!(
                stmt,
                Stmt::Return { .. }
                    | Stmt::Break { .. }
                    | Stmt::Continue { .. }
                    | Stmt::Expr(Expr::Break { .. })
                    | Stmt::Expr(Expr::Continue { .. })
            );
            if syntactic || matches!(self.unifier.resolve(&result), Type::Never) {
                diverged = Some(match stmt {
                    Stmt::Return { .. } => "`return`",
                    Stmt::Break { .. } => "`break`",
                    Stmt::Continue { .. } => "`continue`",
                    Stmt::Expr(Expr::Break { .. }) => "`break`",
                    Stmt::Expr(Expr::Continue { .. }) => "`continue`",
                    _ => "statement",
                });
            }
        }
        self.last_block_tail = block
            .stmts
            .last()
            .map(|s| (s.span(), self.unifier.resolve(&result)));
        self.last_block_diverges = diverged.is_some();
        self.pop_scope();
        result
    }

    /// Check a block whose value is discarded (loop bodies): tail
    /// expressions are discards, so must-use warnings apply to them.
    fn check_block_discarded(&mut self, block: &Block) -> Type {
        let prev = std::mem::replace(&mut self.tail_is_value, false);
        let t = self.check_block(block);
        self.tail_is_value = prev;
        t
    }

    /// Check a named function body: its tail expression is **discarded**.
    /// A named function yields a value only through `return`; block
    /// expressions and closures keep their tail-value semantics
    /// (`check_fn_body_block`'s old behaviour). Discarding the tail also
    /// gives `Result`/`Option` tails the must-use warning they deserve.
    fn check_named_fn_body(&mut self, block: &Block) -> Type {
        let prev = std::mem::replace(&mut self.tail_is_value, false);
        let t = self.check_block(block);
        self.tail_is_value = prev;
        t
    }

    /// Sherlock: warn when a value-position expression discards a
    /// `Result`/`Option`. Structural expressions (if/match/blocks) flow
    /// from their inner statements, which are checked on their own.
    /// Tail exemption lives with the caller: only `Stmt::Expr` tails
    /// are block values (`defer` tails are not — its value is `unit`).
    fn warn_if_discarded(&mut self, e: &Expr, t: &Type) {
        if matches!(
            e,
            Expr::If { .. }
                | Expr::While { .. }
                | Expr::Match { .. }
                | Expr::IfLet { .. }
                | Expr::Block(_)
        ) {
            return;
        }
        match self.unifier.resolve(t) {
            Type::Result(_, _) => {
                let mut diag = DiagKind::DiscardedNonUnitValue {
                    span: e.span(),
                    custom_message: Some("unused `Result` — errors are silently discarded".into()),
                }
                .into_raw();
                diag.span = Some(e.span());
                diag = diag.with_note(
                    "use `?` to propagate, `match` to handle, or `_ :=` to ignore it explicitly",
                );
                self.errors.push(diag);
            }
            Type::Option(_) => {
                let mut diag = DiagKind::DiscardedNonUnitValue {
                    span: e.span(),
                    custom_message: Some(
                        "unused `Option` — a missing value is silently discarded".into(),
                    ),
                }
                .into_raw();
                diag.span = Some(e.span());
                diag = diag.with_note(
                    "use `?` to propagate, `match` to handle, or `_ :=` to ignore it explicitly",
                );
                self.errors.push(diag);
            }
            _ => {}
        }
    }

    // --- expressions ------------------------------------------------------

    /// Check an expression, recording its resolved type keyed by scoped key
    /// so the HIR could bindings can be built deterministically afterward.
    /// The key pairs the span with the enclosing top-level item: bare spans
    /// repeat across modules (offsets restart at 0 per file).
    /// Resolve a named-function value type (`p1.greet` from using a bare
    /// function name as a value) to its `Func` type so it unifies with
    /// func-typed positions like struct fields (#385). Generic functions
    /// stay `Named` (using one as a value errors at lookup).
    fn resolve_fn_value(&mut self, t: Type) -> Type {
        match t {
            Type::Named(ref n) => match zz_checker_core::lookup_std(&self.funcs, n).cloned() {
                Some(sig) if sig.generics.is_empty() => {
                    let (ps, ret, _) = self.instantiate(&sig);
                    Type::Func(ps, Box::new(ret))
                }
                _ => t,
            },
            other => other,
        }
    }

    fn check_expr(&mut self, e: &Expr) -> Type {
        let ty = self.check_expr_impl(e);
        // Unresolved types stay as `Var`s during the walk; the typed map is
        // deep-resolved at the end (see `check_program_typed`).
        let key = self.scope_key(e.span());
        self.span_types.insert(key, ty.clone());
        ty
    }

    fn check_expr_expect(
        &mut self,
        e: &Expr,
        exp: &Expectation,
        expected_span: Option<Span>,
    ) -> Type {
        match exp {
            Expectation::HasType(expected) => {
                // Integer literals create inference variables when they have
                // a numeric expectation (Int or Float), so they bind to the
                // expected type directly (e.g. `return 1` for `-> float`,
                // `x: float = 1`). They default to `int` at module end if
                // unresolved. For non-numeric expected types (str, bool, etc.),
                // fall through to normal checking which produces a type mismatch.
                if let Expr::Int { value: _, span, .. } = e {
                    if matches!(expected, Type::Int | Type::Float) {
                        let Type::Var(id) = self.unifier.fresh_var_at(*span, "integer literal")
                        else {
                            unreachable!("fresh_var_at always returns Type::Var")
                        };
                        self.infer_ctxt.vars.push(VarData {
                            origin: VarOrigin {
                                span: *span,
                                reason: "integer literal",
                            },
                            value: Type::Var(id),
                            default: Some(Type::Int),
                        });
                        if let Err(err) = self.unifier.unify(&Type::Var(id), expected) {
                            let mut err = err;
                            if let Some(s) = expected_span {
                                err.right_span = Some(s);
                            }
                            err.left_span = Some(e.span());
                            self.report_mismatch(err, e.span());
                        }
                        return Type::Var(id);
                    }
                }
                // Propagate array element expectations downward so each
                // element is checked against the expected element type.
                if let (Expr::Array { elems, span, .. }, Type::Array(elem_ty)) = (e, expected) {
                    let ty = check_expr_array(self, elems, *span, Some(elem_ty));
                    if let Err(err) = self.unifier.unify(&ty, expected) {
                        let mut err = err;
                        if let Some(s) = expected_span {
                            err.right_span = Some(s);
                        }
                        err.left_span = Some(e.span());
                        self.report_mismatch(err, e.span());
                    }
                    return ty;
                }
                let ty = self.check_expr_impl(e);
                if let Err(mut err) = self.unifier.unify(&ty, expected) {
                    if let Some(s) = expected_span {
                        err.right_span = Some(s);
                    }
                    err.left_span = Some(e.span());
                    self.report_mismatch(err, e.span());
                }
                ty
            }
            Expectation::HasTypeLike(_hint) => {
                // TODO: hint-based defaulting (e.g. "numeric" -> int)
                // for integer literals as {integer}.
                self.check_expr_impl(e)
            }
            Expectation::None => self.check_expr_impl(e),
        }
    }

    fn check_expr_impl(&mut self, e: &Expr) -> Type {
        match e {
            Expr::Int { .. } => Type::Int,
            Expr::Float { .. } => Type::Float,
            Expr::Str { .. } => Type::Str,
            Expr::Bool { .. } => Type::Bool,
            Expr::Ident { name, span, .. } => self.lookup(name, *span),
            Expr::Path {
                parts,
                span,
                node_id,
            } => {
                // Unit-variant value (`Token.Eof`, no parens): a path, not
                // a call. Resolves against the enum table; payload
                // variants must use call form (`Token.IntLit(1)`).
                if parts.len() >= 2 {
                    let enum_head = parts[..parts.len() - 1].join(".");
                    let canonical_head = self.canonical_enum_name(&enum_head);
                    if self.enums.contains_key(&canonical_head)
                        && !self.funcs.contains_key(&parts.join("."))
                        && self.lookup_opt(&enum_head).is_none()
                    {
                        let variant = parts.last().cloned().unwrap_or_default();
                        if let Some(index) = self
                            .enums
                            .get(&canonical_head)
                            .and_then(|sig| sig.variants.iter().position(|(v, _)| v == &variant))
                        {
                            self.record_resolution(
                                *node_id,
                                Resolution::VariantId {
                                    enum_name: canonical_head.clone(),
                                    variant: variant.clone(),
                                    index,
                                },
                            );
                        }
                        if self
                            .enum_variant_payload(&canonical_head, &variant, *span)
                            .is_some_and(|p| p.is_some())
                        {
                            let mut diag = DiagKind::EnumVariantHoldsAValue {
                                variant: format!("{canonical_head}.{variant}"),
                                span: *span,
                                custom_message: Some(format!(
                                    "variant `{canonical_head}.{variant}` holds a value: construct it as `{canonical_head}.{variant}(...)`"
                                )),
                            }
                            .into_raw();
                            diag.span = Some(*span);
                            self.errors.push(diag);
                        }
                        if canonical_head.contains('.') {
                            self.used_names.insert(canonical_head.clone());
                        }
                        // Mark the variant as used for dead-variant detection.
                        if !variant.is_empty() {
                            self.used_enum_variants
                                .insert((canonical_head.clone(), variant.clone()));
                        }
                        // Generic parameters stay inference variables
                        // (defaulted like `Option` when never constrained).
                        let (gen_vars, _) = self.fresh_enum_vars(&canonical_head);
                        return Type::Enum(canonical_head, gen_vars);
                    }
                }
                let ty = self.lookup_path(parts, *span);
                // Identifier chains (`p.x`, `a.b.c`) parse as paths; record
                // the struct field slot for the final segment.
                if parts.len() >= 2 {
                    let mut cur = self.lookup_opt(&parts[0]);
                    for (i, field) in parts[1..].iter().enumerate() {
                        let Some(t) = cur.take() else { break };
                        let Type::Struct(sname, args) = self.unifier.resolve(&t) else {
                            break;
                        };
                        let Some(sig) = self.structs.get(&sname) else {
                            break;
                        };
                        let Some(index) = sig.fields.iter().position(|(n, _)| n == field) else {
                            break;
                        };
                        let field_ty = sig.fields[index].1.clone();
                        let generics = sig.generics.clone();
                        if i + 2 == parts.len() {
                            self.record_resolution(
                                *node_id,
                                Resolution::FieldIndex {
                                    struct_name: sname,
                                    field: field.clone(),
                                    index,
                                },
                            );
                            break;
                        }
                        let mut subs = std::collections::HashMap::new();
                        for (g, a) in generics.iter().zip(args.iter()) {
                            subs.insert(g.clone(), a.clone());
                        }
                        cur = Some(if subs.is_empty() {
                            field_ty
                        } else {
                            zz_infer::subst(&field_ty, &subs)
                        });
                    }
                }
                ty
            }
            Expr::Field {
                obj,
                name,
                span,
                node_id,
            } => {
                let ot = self.check_expr(obj);
                let ot = self.unifier.resolve(&ot);
                match ot {
                    Type::Struct(sname, args) => {
                        let ty = self.struct_field_access(&sname, &args, name, *span);
                        if let Some(index) = self
                            .structs
                            .get(&sname)
                            .and_then(|sig| sig.fields.iter().position(|(n, _)| n == name))
                        {
                            self.record_resolution(
                                *node_id,
                                Resolution::FieldIndex {
                                    struct_name: sname.clone(),
                                    field: name.clone(),
                                    index,
                                },
                            );
                        }
                        ty
                    }
                    Type::Dict(k, v) => {
                        // Dict field access: req.body returns the value type
                        if let Err(e) = self.unifier.unify(&Type::Str, &k) {
                            self.report_mismatch(e, *span);
                        }
                        *v
                    }
                    Type::HttpRequest => {
                        // Typed request field access: `req.method/path/body`
                        // are `str`; `req.headers/query/params` are `{str: str}`.
                        match name.as_str() {
                            "method" | "path" | "body" => Type::Str,
                            "headers" | "query" | "params" => {
                                Type::Dict(Box::new(Type::Str), Box::new(Type::Str))
                            }
                            _ => {
                                let candidates: Vec<&str> =
                                    vec!["method", "path", "body", "headers", "query", "params"];
                                let top = suggest_top3(name, &candidates);
                                let mut diag = DiagKind::HttpRequestNoField {
                                    name: name.clone(),
                                    span: *span,
                                    custom_message: None,
                                }
                                .into_raw();
                                diag.span = Some(*span);
                                if top.len() == 1 {
                                    diag = diag
                                        .with_note(format!("did you mean `{}`?", top[0]))
                                        .with_fixit(FixIt::safe(
                                            *span,
                                            top[0].to_string(),
                                            "replace field name",
                                        ));
                                } else if !top.is_empty() {
                                    let names: Vec<String> =
                                        top.iter().map(|s| s.to_string()).collect();
                                    diag = diag.with_note(format!(
                                        "did you mean `{}`?",
                                        names.join("`, `")
                                    ));
                                }
                                self.errors.push(diag);
                                Type::Unit
                            }
                        }
                    }
                    Type::Var(_id) => {
                        // Inference variable — not yet resolved (e.g. untyped closure param).
                        // Return a fresh var; unification will catch real mismatches later.
                        self.unifier.fresh_var_at(*span, "field access")
                    }
                    Type::Error => Type::Error,
                    other => {
                        let method = name.clone();
                        let ns = match &other {
                            Type::Str => Some("str"),
                            Type::Array(_) => Some("vec"),
                            Type::Option(_) => Some("option"),
                            Type::Result(_, _) => Some("result"),
                            Type::Int => Some("int"),
                            Type::Float => Some("float"),
                            Type::Bool => Some("bool"),
                            _ => None,
                        };
                        if let Some(ns) = ns {
                            if let Some(sig) =
                                zz_checker_core::lookup_std(&self.funcs, &format!("{ns}.{method}"))
                                    .cloned()
                            {
                                let (ps, ret, subs) = self.instantiate(&sig);
                                if !ps.is_empty() {
                                    if let Err(e) = self.unifier.unify(&other, &ps[0]) {
                                        self.report_mismatch(e, *span);
                                    }
                                }
                                self.defer_bounds(&sig, &subs, *span);
                                return ret;
                            }
                        }
                        // Unknown method: offer "did you mean" + safe fixit when there's a
                        // confident candidate; otherwise emit the plain field error.
                        let candidates: Vec<(String, zz_checker_core::FuncSig)> = {
                            let mut c: Vec<(String, zz_checker_core::FuncSig)> = Vec::new();
                            let ns_prefix: String = match &other {
                                Type::Str => "str".into(),
                                Type::Array(_) => "vec".into(),
                                Type::Bytes => "bytes".into(),
                                Type::Option(_) => "option".into(),
                                Type::Result(_, _) => "result".into(),
                                Type::Int => "int".into(),
                                Type::Float => "float".into(),
                                Type::Bool => "bool".into(),
                                Type::Struct(sname, _) => sname.clone(),
                                Type::Enum(ename, _) => ename.clone(),
                                _ => String::new(),
                            };
                            if !ns_prefix.is_empty() {
                                // Methods are registered either fully
                                // qualified (`std.vec.len`) or under the
                                // module namespace (`vec.len`), depending on
                                // how they entered `funcs`; accept both.
                                let prefixes =
                                    [format!("std.{ns_prefix}."), format!("{ns_prefix}.")];
                                for (k, sig) in self.funcs.iter() {
                                    for prefix in &prefixes {
                                        if let Some(rest) = k.strip_prefix(prefix.as_str()) {
                                            if !rest.contains('.') {
                                                c.push((rest.to_string(), sig.clone()));
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            c.sort_by(|a, b| a.0.cmp(&b.0));
                            c
                        };
                        if !candidates.is_empty() {
                            let candidate_names: Vec<&str> =
                                candidates.iter().map(|(n, _)| n.as_str()).collect();
                            let ranked =
                                zz_suggest::suggest_ranked(&method, &candidate_names, None);
                            let top: Vec<&str> = ranked
                                .iter()
                                .filter(|s| {
                                    zz_suggest::common_prefix_len_ci(&method, s.candidate) >= 1
                                })
                                .take(3)
                                .map(|s| s.candidate)
                                .collect();
                            if !top.is_empty() {
                                if top.len() == 1 {
                                    let note = format!("did you mean `{}`?", top[0]);
                                    let mut diag = DiagKind::UnknownMethod {
                                        method,
                                        on_type: format!("{other}"),
                                        span: *span,
                                        custom_message: None,
                                    }
                                    .into_raw();
                                    diag.span = Some(*span);
                                    diag = diag.with_note(note).with_fixit(FixIt::safe(
                                        *span,
                                        top[0].to_string(),
                                        "replace method name",
                                    ));
                                    self.errors.push(diag);
                                    return Type::Error;
                                } else {
                                    let alternatives: Vec<String> =
                                        top.iter().map(|s| s.to_string()).collect();
                                    let alt_list = alternatives.join("`, `");
                                    let mut diag = DiagKind::UnknownMethod {
                                        method,
                                        on_type: format!("{other}"),
                                        span: *span,
                                        custom_message: None,
                                    }
                                    .into_raw();
                                    diag.span = Some(*span);
                                    diag = diag
                                        .with_note(format!(
                                            "did you mean `{}`? (`{alt_list}`)",
                                            top[0]
                                        ))
                                        .with_fixit(FixIt::ambiguous(
                                            *span,
                                            top[0].to_string(),
                                            "replace method name",
                                            alternatives,
                                        ));
                                    self.errors.push(diag);
                                    return Type::Error;
                                }
                            }
                        }
                        let mut diag = DiagKind::FieldAccessOnNonStruct {
                            field: name.clone(),
                            ty: format!("{other}"),
                            span: *span,
                            custom_message: None,
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        // No close spelling: list what does exist so the
                        // reader is not left guessing (`xs.lenght()` →
                        // available `vec` methods include `len`).
                        if !candidates.is_empty() {
                            let mut names: Vec<&str> =
                                candidates.iter().map(|(n, _)| n.as_str()).collect();
                            names.sort_unstable();
                            let shown: Vec<&str> = names.iter().take(8).copied().collect();
                            let more = if names.len() > shown.len() {
                                ", …"
                            } else {
                                ""
                            };
                            diag = diag.with_note(format!(
                                "available methods: {}{more}",
                                shown.join(", ")
                            ));
                        }
                        self.errors.push(diag);
                        Type::Unit
                    }
                }
            }
            Expr::Range { start, end, .. } => {
                let st = self.check_expr(start);
                let et = self.check_expr(end);
                for (t, s) in [(st, start.span()), (et, end.span())] {
                    match self.unifier.resolve(&t) {
                        Type::Int => {}
                        Type::Var(id) => {
                            self.unifier.bind(id, Type::Int);
                        }
                        Type::Error => {}
                        other => {
                            let mut diag = DiagKind::TypeMismatch {
                                expected: "int".into(),
                                found: format!("`{other}`"),
                                context: None,
                                expected_span: None,
                                found_span: Some(s),
                                custom_message: Some(format!(
                                    "range bounds must be `int`, found `{other}`"
                                )),
                            }
                            .into_raw();
                            diag.span = Some(s);
                            self.errors.push(diag);
                        }
                    }
                }
                Type::Range(Box::new(Type::Int))
            }
            Expr::StructInit {
                name, fields, span, ..
            } => {
                self.used_names.insert(name.clone());
                // Canonicalize selective imports (`Product` →
                // `product.Product`) so the constructed type matches the
                // qualified spelling everywhere (methods, identity).
                // Messages keep the as-written name.
                let cname = self.canonical_struct_name(name);
                let Some(sig) = self.structs.get(&cname).cloned() else {
                    // Collect bare struct names (last segment after '.') for suggestions.
                    let candidates: Vec<&str> = self
                        .structs
                        .keys()
                        .filter_map(|k| k.rsplit('.').next())
                        .collect();
                    let top = suggest_top3(name, &candidates);
                    let name_span = Span::new(span.start, span.start + name.len() as u32);
                    let mut diag = DiagKind::UnknownStruct {
                        name: name.to_string(),
                        span: name_span,
                        custom_message: None,
                    }
                    .into_raw();
                    diag.span = Some(name_span);
                    if top.len() == 1 {
                        diag = diag
                            .with_note(format!("did you mean `{}`?", top[0]))
                            .with_fixit(FixIt::safe(
                                name_span,
                                top[0].to_string(),
                                "replace struct name",
                            ));
                    } else if !top.is_empty() {
                        let names: Vec<String> = top.iter().map(|s| s.to_string()).collect();
                        diag = diag.with_note(format!("did you mean `{}`?", names.join("`, `")));
                    }
                    self.errors.push(diag);
                    return Type::Unit;
                };
                // Each given field maps to a concrete path: direct fields to
                // `[name]`, promoted (flattened) fields to their embedded
                // prefix + `[name]` (e.g. `id` in `User{id: 1, ...}` maps to
                // `[Base, id]`).
                //
                // Generic parameters instantiate to fresh variables, filled
                // in by unifying each value with its (substituted) field
                // type — so `Box{ v: 1 }` infers `Box<int>`, exactly like a
                // generic function call infers its type arguments.
                let gen_vars: Vec<Type> = sig
                    .generics
                    .iter()
                    .map(|_| self.unifier.fresh_var_at(*span, "generic struct param"))
                    .collect();
                let gen_map: std::collections::HashMap<String, Type> = sig
                    .generics
                    .iter()
                    .cloned()
                    .zip(gen_vars.iter().cloned())
                    .collect();
                let mut given_paths: Vec<Vec<String>> = Vec::new();
                for (fname, fval) in fields {
                    if let Some((_, ft)) = sig.fields.iter().find(|(n, _)| n == fname) {
                        let vt = self.check_expr(fval);
                        let vt = self.resolve_fn_value(vt);
                        let exp = zz_infer::subst(ft, &gen_map);
                        if let Err(e) = self.unifier.unify(&vt, &exp) {
                            self.report_mismatch_with_context(
                                e,
                                fval.span(),
                                format!("field `{fname}` of `{name}`"),
                            );
                        } else {
                            crate::check_stmt::report_field_union_violation(
                                self,
                                name,
                                fname,
                                &vt,
                                &exp,
                                fval.span(),
                            );
                        }
                        given_paths.push(vec![fname.clone()]);
                    } else if let Some((prefix, pft)) =
                        self.resolve_struct_field_generic(&cname, &gen_vars, fname)
                    {
                        if prefix.is_empty() {
                            // Unreachable: direct fields are handled above.
                            continue;
                        }
                        let vt = self.check_expr(fval);
                        let vt = self.resolve_fn_value(vt);
                        if let Err(e) = self.unifier.unify(&vt, &pft) {
                            self.report_mismatch_with_context(
                                e,
                                fval.span(),
                                format!("field `{fname}` of `{name}`"),
                            );
                        } else {
                            crate::check_stmt::report_field_union_violation(
                                self,
                                name,
                                fname,
                                &vt,
                                &pft,
                                fval.span(),
                            );
                        }
                        let mut full = prefix;
                        full.push(fname.clone());
                        given_paths.push(full);
                    } else {
                        // Unknown field: name the fields that do exist and
                        // suggest the closest spelling (`Box { vall: 1 }` →
                        // "did you mean `v`?").
                        let field_names: Vec<&str> =
                            sig.fields.iter().map(|(n, _)| n.as_str()).collect();
                        let top = suggest_top3(fname, &field_names);
                        let mut diag = DiagKind::UnknownField {
                            field: fname.clone(),
                            on_type: name.clone(),
                            span: fval.span(),
                            custom_message: None,
                        }
                        .into_raw();
                        diag.span = Some(fval.span());
                        if top.len() == 1 {
                            diag = diag.with_note(format!("did you mean `{}`?", top[0]));
                        } else if !top.is_empty() {
                            let names: Vec<String> = top.iter().map(|s| s.to_string()).collect();
                            diag =
                                diag.with_note(format!("did you mean `{}`?", names.join("`, `")));
                        } else {
                            diag = diag.with_note(format!(
                                "`{name}` has fields: {}",
                                field_names.join(", ")
                            ));
                        }
                        self.errors.push(diag);
                    }
                }
                // An explicit embedded value and flattened leaves inside the
                // same subtree are ambiguous: reject rather than guess.
                for (i, a) in given_paths.iter().enumerate() {
                    for b in given_paths.iter().skip(i + 1) {
                        let conflict = (a.len() < b.len() && b.starts_with(a))
                            || (b.len() < a.len() && a.starts_with(b));
                        if conflict {
                            let (outer, _inner) = if a.len() < b.len() { (a, b) } else { (b, a) };
                            let mut diag = DiagKind::EnumInitError {
                                name: name.clone(),
                                span: *span,
                                custom_message: Some(format!(
                                    "conflicts with embedded value `{}`",
                                    outer.join(".")
                                )),
                            }
                            .into_raw();
                            diag.span = Some(*span);
                            self.errors.push(diag);
                        }
                    }
                }
                // Verify all required fields are provided (flattened leaves
                // count toward their embedded subtree).
                if let Some(leaf) = self.first_uncovered_leaf(&cname, &[], &given_paths, 0) {
                    let mut diag = DiagKind::EnumInitError {
                        name: name.clone(),
                        span: *span,
                        custom_message: Some(format!(
                            "missing field `{}` in struct literal `{}`",
                            leaf.join("."),
                            name
                        )),
                    }
                    .into_raw();
                    diag.span = Some(*span);
                    self.errors.push(diag);
                }
                Type::Struct(
                    cname,
                    gen_vars
                        .iter()
                        .map(|v| self.unifier.resolve_deep(v))
                        .collect(),
                )
            }
            Expr::Index {
                obj, index, span, ..
            } => {
                let ot = self.check_expr(obj);
                let ot = self.unifier.resolve(&ot);
                let it = self.check_expr(index);
                match ot {
                    Type::Array(elem) => {
                        self.ensure_int(it, index.span());
                        if let Expr::Array { elems, .. } = obj.as_ref() {
                            self.check_literal_array_index(elems.len(), index);
                        }
                        *elem
                    }
                    Type::Bytes => {
                        self.ensure_int(it, index.span());
                        Type::Int
                    }
                    Type::Dict(k, v) => {
                        if let Err(e) = self.unifier.unify(&it, &k) {
                            self.report_mismatch(e, index.span());
                        }
                        *v
                    }
                    Type::Str => {
                        self.ensure_int(it, index.span());
                        Type::Str
                    }
                    Type::Tuple(elems) => self.check_tuple_index(&elems, index),
                    Type::Var(_) => {
                        let mut diag = DiagKind::TypeInferenceFailed {
                            name: "indexed value".into(),
                            span: *span,
                            custom_message: Some(
                                "cannot index a value whose type could not be inferred".into(),
                            ),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                    Type::Error => Type::Unit,
                    other => {
                        let mut diag = DiagKind::IndexOnIncompatibleType {
                            ty: format!("{other}"),
                            span: *span,
                            custom_message: None,
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                }
            }
            Expr::Slice {
                obj,
                start,
                end,
                span,
                ..
            } => {
                let ot = self.check_expr(obj);
                let ot = self.unifier.resolve(&ot);
                for bound in [start.as_deref(), end.as_deref()].into_iter().flatten() {
                    let bt = self.check_expr(bound);
                    self.ensure_int(bt, bound.span());
                }
                match ot {
                    Type::Array(elem) => Type::Array(elem),
                    Type::Bytes => Type::Bytes,
                    Type::Str => Type::Str,
                    Type::Var(_) => {
                        let mut diag = DiagKind::TypeInferenceFailed {
                            name: "sliced value".into(),
                            span: *span,
                            custom_message: Some(
                                "cannot slice a value whose type could not be inferred".into(),
                            ),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                    Type::Error => Type::Unit,
                    other => {
                        let mut diag = DiagKind::CannotSliceValue {
                            ty: format!("{other}"),
                            span: *span,
                            custom_message: None,
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                }
            }
            Expr::Fmt { parts, .. } => {
                for part in parts {
                    if let FmtPart::Expr(e, _) = part {
                        let _ = self.check_expr(e);
                    }
                }
                Type::Str
            }
            Expr::Paren { expr, .. } => self.check_expr(expr),
            Expr::Unary { op, expr, span, .. } => self.check_unary(*op, expr, *span),
            Expr::Binary {
                op,
                left,
                right,
                span,
                ..
            } => self.check_binary(*op, left, right, *span),
            Expr::Call {
                callee,
                args,
                named,
                span,
                node_id,
            } => self.check_call(callee, args, named, *span, *node_id),
            Expr::Closure {
                params,
                ret_ty,
                body,
                span,
                ..
            } => self.check_closure(params, ret_ty.as_ref(), body, *span, None),
            Expr::If {
                cond,
                then,
                els,
                span,
                ..
            } => {
                // Flow-sensitive narrowing: `if x is T` narrows `x` (when it
                // is a variable) to `T` in the then-branch, and to the
                // complement (original type minus `T`) in the else-branch.
                // The narrowed type is recorded in the current scope's
                // narrowing map before checking each branch and removed
                // afterward so it cannot leak past the `if`.
                let narrowed: Option<(String, Type, Type)> = match cond.as_ref() {
                    Expr::Is { expr, ty, .. } => {
                        if let Expr::Ident { name, .. } = expr.as_ref() {
                            let narrowed_ty = self.ast_to_type(ty, &[]);
                            // Capture the original type before narrowing so
                            // the else-branch complement can be computed.
                            let original_ty = self.lookup_opt(name).unwrap_or(Type::Never);
                            Some((name.clone(), narrowed_ty, original_ty))
                        } else {
                            None
                        }
                    }
                    _ => None,
                };
                let ct = self.check_expr(cond);
                let glob_hint = match cond.as_ref() {
                    Expr::Str { value, .. } if Self::looks_like_glob(value) => Some(value.as_str()),
                    _ => None,
                };
                self.ensure_bool(ct, cond.span(), glob_hint);
                if let Some((name, narrowed_ty, _)) = &narrowed {
                    self.narrow(name.clone(), narrowed_ty.clone());
                }
                let tt = self.check_block(then);
                // Remove then-branch narrowing.
                if let Some((name, _, _)) = &narrowed {
                    let depth = self.env.len().saturating_sub(1);
                    self.narrowing
                        .get_mut(depth)
                        .expect("narrowing map is kept parallel to env")
                        .remove(name);
                }
                // Else-branch complement narrowing: `x` keeps its original
                // type minus the narrowed type.
                if let Some((name, narrowed_ty, original_ty)) = &narrowed {
                    let negated = Self::negate_type(original_ty, narrowed_ty);
                    self.narrow(name.clone(), negated);
                }
                let et = match els {
                    Some(e) => self.check_expr(e),
                    None => {
                        // If the then-block contains a `return`, its type
                        // may be `Never` (e.g. `if x { return 5 }`), but
                        // that's fine — the return short-circuits. Either
                        // way the expression yields unit when the branch
                        // is not taken, so the if-expression types as
                        // unit (this rejects a trailing no-else
                        // if-with-return in a non-unit function, since
                        // the fall-through path yields unit).
                        if !Self::block_has_return(then) {
                            let tt_r = self.unifier.resolve(&tt);
                            match tt_r {
                                Type::Unit | Type::Never | Type::Var(_) => {
                                    if let Err(err) = self.unifier.unify(&Type::Unit, &tt) {
                                        self.report_mismatch(err, *span);
                                    }
                                }
                                _ => {
                                    // Trailing value discarded (#388): point
                                    // at the tail statement that produced
                                    // it, not the `if` — the old span
                                    // (whole `if`) read as if the
                                    // condition failed with reversed
                                    // types. Vars/aliases keep the unify
                                    // path (it pins them to unit).
                                    let tail = then.stmts.last().map(|s| s.span()).unwrap_or(*span);
                                    let mut diag = DiagKind::TypeMismatch {
                                        expected: "unit".into(),
                                        found: format!("`{tt_r}`"),
                                        context: None,
                                        expected_span: None,
                                        found_span: Some(tail),
                                        custom_message: Some(format!(
                                            "value of type `{tt_r}` discarded: `if` without `else` used as a statement must end in `unit`"
                                        )),
                                    }.into_raw();
                                    diag.span = Some(tail);
                                    diag = diag.with_note(
                                        "assign the value or end the branch with a statement of type `unit`",
                                    );
                                    self.errors.push(diag);
                                }
                            }
                        }
                        Type::Unit
                    }
                };
                if let Some((name, _, _)) = &narrowed {
                    let depth = self.env.len().saturating_sub(1);
                    self.narrowing
                        .get_mut(depth)
                        .expect("narrowing map is kept parallel to env")
                        .remove(name);
                }
                // Join: a divergent arm vanishes (join(Never, T)
                // = T) — only arms that can yield values constrain
                // each other.
                let tt_r = self.unifier.resolve(&tt);
                let et_r = self.unifier.resolve(&et);
                match (tt_r, et_r) {
                    (Type::Never, Type::Never) => Type::Never,
                    (Type::Never, _) => et,
                    (_, Type::Never) => tt,
                    _ => {
                        if let Err(err) = self.unifier.unify(&et, &tt) {
                            self.report_mismatch(err, e.span());
                        }
                        tt
                    }
                }
            }
            Expr::While { cond, body, .. } => {
                let ct = self.check_expr(cond);
                let glob_hint = match cond.as_ref() {
                    Expr::Str { value, .. } if Self::looks_like_glob(value) => Some(value.as_str()),
                    _ => None,
                };
                self.ensure_bool(ct, cond.span(), glob_hint);
                self.loop_depth += 1;
                self.check_block_discarded(body);
                self.loop_depth -= 1;
                // `while true` without a `break` never leaves the loop, so
                // a named function whose body ends in one does not fall
                // through (e.g. `func serve() -> int { while true { ... return } }`).
                let diverges = matches!(cond.as_ref(), Expr::Bool { value: true, .. })
                    && !Self::block_has_break(body);
                if diverges {
                    Type::Never
                } else {
                    Type::Unit
                }
            }
            Expr::Match {
                scrutinee,
                arms,
                span,
                ..
            } => self.check_match(scrutinee, arms, *span),
            Expr::IfLet {
                pat,
                value,
                then,
                els,
                span,
                ..
            } => {
                let vt = self.check_expr(value);
                self.push_scope();
                self.bind_pattern(pat, &vt);
                let tt = self.check_block(then);
                self.pop_scope();
                match els {
                    Some(e) => {
                        let et = self.check_expr(e);
                        // Join: a divergent arm vanishes (join(Never, T)
                        // = T) — only arms that can yield values constrain
                        // each other.
                        let tt_r = self.unifier.resolve(&tt);
                        let et_r = self.unifier.resolve(&et);
                        match (tt_r, et_r) {
                            (Type::Never, Type::Never) => Type::Never,
                            (Type::Never, _) => et,
                            (_, Type::Never) => tt,
                            _ => {
                                if let Err(err) = self.unifier.unify(&et, &tt) {
                                    self.report_mismatch(err, e.span());
                                }
                                tt
                            }
                        }
                    }
                    None => {
                        let tt_r = self.unifier.resolve(&tt);
                        match tt_r {
                            Type::Unit | Type::Never | Type::Var(_) => {
                                if let Err(err) = self.unifier.unify(&Type::Unit, &tt) {
                                    self.report_mismatch(err, *span);
                                }
                            }
                            _ => {
                                // Same discarded-tail rule as `if` (#388).
                                let tail = then.stmts.last().map(|s| s.span()).unwrap_or(*span);
                                let mut diag = DiagKind::TypeMismatch {
                                    expected: "unit".into(),
                                    found: format!("`{tt_r}`"),
                                    context: None,
                                    expected_span: None,
                                    found_span: Some(tail),
                                    custom_message: Some(format!(
                                        "value of type `{tt_r}` discarded: `if let` without `else` used as a statement must end in `unit`"
                                    )),
                                }.into_raw();
                                diag.span = Some(tail);
                                diag = diag.with_note(
                                    "assign the value or end the branch with a statement of type `unit`",
                                );
                                self.errors.push(diag);
                            }
                        }
                        Type::Unit
                    }
                }
            }
            Expr::Is { expr, ty, .. } => {
                // Type test `expr is T` → `bool`. The written target type is
                // resolved (errors reported inline) but we do not reject the
                // test statically — `is` is a runtime check, so a concrete
                // mismatch just means the then-branch is unreachable.
                let _ = self.check_expr(expr);
                let _ = self.ast_to_type(ty, &[]);
                Type::Bool
            }
            Expr::Try { expr, span, .. } => self.check_try(expr, *span),
            Expr::Block(b) => self.check_block(b),
            Expr::Array { elems, .. } => {
                let types: Vec<Type> = elems.iter().map(|e| self.check_expr(e)).collect();
                let elem_t = self.merge_types(types);
                Type::Array(Box::new(elem_t))
            }
            Expr::Tuple { items, .. } => {
                // `()` is the unit value, not a zero-field tuple (#712):
                // match arms spell unit either way (`=> ()` / `=> {}`), and
                // both must unify with a unit-yielding arm.
                if items.is_empty() {
                    Type::Unit
                } else {
                    let types: Vec<Type> = items.iter().map(|e| self.check_expr(e)).collect();
                    Type::Tuple(types)
                }
            }
            Expr::ListComp {
                body,
                var,
                iter,
                filter,
                span,
                ..
            } => {
                let it = self.check_expr(iter);
                let it = self.unifier.resolve(&it);
                let elem = match it {
                    Type::Array(elem) => *elem,
                    Type::Range(elem) => *elem,
                    Type::Var(_) => {
                        let mut diag = DiagKind::TypeInferenceFailed {
                            name: "iterated value".into(),
                            span: *span,
                            custom_message: Some(
                                "cannot iterate a value whose type could not be inferred".into(),
                            ),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                    other => {
                        let mut diag = DiagKind::CannotIterateValue {
                            ty: format!("{other}"),
                            span: *span,
                            custom_message: None,
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Unit
                    }
                };
                self.push_scope();
                self.define_at(&var.name, elem, var.span);
                if let Some(f) = filter {
                    let ft = self.check_expr(f);
                    let ft = self.unifier.resolve(&ft);
                    if let Err(e) = self.unifier.unify(&ft, &Type::Bool) {
                        self.report_mismatch(e, f.span());
                    }
                }
                let body_t = self.check_expr(body);
                self.pop_scope();
                Type::Array(Box::new(body_t))
            }
            Expr::Dict { entries, .. } => {
                let mut key_types = Vec::new();
                let mut val_types = Vec::new();
                for (k, v) in entries {
                    key_types.push(self.check_expr(k));
                    val_types.push(self.check_expr(v));
                }
                let key_t = self.merge_types(key_types);
                let val_t = self.merge_types(val_types);
                Type::Dict(Box::new(key_t), Box::new(val_t))
            }
            Expr::Break { span, .. } => {
                if self.loop_depth == 0 {
                    let mut diag = DiagKind::ControlFlowOutsideContext {
                        keyword: "break".into(),
                        span: *span,
                        custom_message: Some("`break` outside of a loop".into()),
                    }
                    .into_raw();
                    diag.span = Some(*span);
                    diag = diag.with_note("wrap in `loop`, `while`, or `for`");
                    self.errors.push(diag);
                }
                Type::Unit
            }
            Expr::Continue { span, .. } => {
                if self.loop_depth == 0 {
                    let mut diag = DiagKind::ControlFlowOutsideContext {
                        keyword: "continue".into(),
                        span: *span,
                        custom_message: Some("`continue` outside of a loop".into()),
                    }
                    .into_raw();
                    diag.span = Some(*span);
                    diag = diag.with_note("wrap in `loop`, `while`, or `for`");
                    self.errors.push(diag);
                }
                Type::Unit
            }
            Expr::Variant {
                name,
                arg,
                span,
                node_id,
            } => {
                let arg_t = arg.as_ref().map(|a| self.check_expr(a));
                let recorded_variant = match name.as_str() {
                    "ok" => Some(("Result", 0)),
                    "err" => Some(("Result", 1)),
                    "some" => Some(("Option", 0)),
                    "none" => Some(("Option", 1)),
                    _ => None,
                };
                if let Some((enum_name, index)) = recorded_variant {
                    self.record_resolution(
                        *node_id,
                        Resolution::VariantId {
                            enum_name: enum_name.to_string(),
                            variant: name.clone(),
                            index,
                        },
                    );
                }
                match (name.as_str(), arg_t) {
                    ("ok", Some(t)) => Type::Result(
                        Box::new(t),
                        Box::new(self.unifier.fresh_var_at(*span, ".ok error")),
                    ),
                    ("ok", None) => {
                        let mut diag = DiagKind::PatternArgumentError {
                            variant: ".ok".into(),
                            span: *span,
                            custom_message: Some("`.ok` requires an argument".into()),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Result(
                            Box::new(Type::Unit),
                            Box::new(self.unifier.fresh_var_at(*span, ".ok error")),
                        )
                    }
                    ("err", Some(e)) => Type::Result(
                        Box::new(self.unifier.fresh_var_at(*span, ".err ok")),
                        Box::new(e),
                    ),
                    ("err", None) => {
                        let mut diag = DiagKind::PatternArgumentError {
                            variant: ".err".into(),
                            span: *span,
                            custom_message: Some("`.err` requires an argument".into()),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Result(
                            Box::new(self.unifier.fresh_var_at(*span, ".err ok")),
                            Box::new(Type::Unit),
                        )
                    }
                    ("some", Some(t)) => Type::Option(Box::new(t)),
                    ("some", None) => {
                        let mut diag = DiagKind::PatternArgumentError {
                            variant: ".some".into(),
                            span: *span,
                            custom_message: Some("`.some` requires an argument".into()),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Option(Box::new(Type::Unit))
                    }
                    ("none", None) => {
                        Type::Option(Box::new(self.unifier.fresh_var_at(*span, ".none")))
                    }
                    ("none", Some(_)) => {
                        let mut diag = DiagKind::PatternArgumentError {
                            variant: ".none".into(),
                            span: *span,
                            custom_message: Some("`.none` takes no argument".into()),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        Type::Option(Box::new(self.unifier.fresh_var_at(*span, ".none")))
                    }
                    (other, _) => {
                        let candidates: Vec<&str> = vec!["ok", "err", "some", "none"];
                        let top = suggest_top3(other, &candidates);
                        let mut diag = DiagKind::UnknownVariant {
                            variant: format!(".{other}"),
                            on_enum: "".into(),
                            span: *span,
                            custom_message: Some(format!("unknown variant `.{other}`")),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        if top.len() == 1 {
                            diag = diag
                                .with_note(format!("did you mean `.{}`?", top[0]))
                                .with_fixit(FixIt::safe(
                                    *span,
                                    format!(".{}", top[0]),
                                    "replace variant name",
                                ));
                        } else if !top.is_empty() {
                            let names: Vec<String> =
                                top.iter().map(|s| format!(".{}", s)).collect();
                            diag =
                                diag.with_note(format!("did you mean `{}`?", names.join("`, `")));
                        }
                        self.errors.push(diag);
                        Type::Unit
                    }
                }
            }
        }
    }

    fn check_unary(&mut self, op: UnOp, expr: &Expr, span: Span) -> Type {
        let t = self.check_expr(expr);
        let t = self.unifier.resolve(&t);
        match op {
            UnOp::Not => match t {
                Type::Bool => Type::Bool,
                Type::Var(id) => {
                    self.unifier.bind(id, Type::Bool);
                    Type::Bool
                }
                other => {
                    let mut diag = DiagKind::ExpectedBoolean {
                        found: format!("{other}"),
                        span,
                        custom_message: Some(format!("expected `bool`, found `{other}`")),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                    Type::Bool
                }
            },
            UnOp::BitNot => match t {
                Type::Int => Type::Int,
                Type::Var(id) => {
                    self.unifier.bind(id, Type::Int);
                    Type::Int
                }
                other => {
                    let mut diag = DiagKind::InvalidOperandForUnaryOperator {
                        op: "~".into(),
                        ty: format!("{other}"),
                        span,
                        custom_message: Some(
                            "bitwise `~` requires an `int` operand, found `{other}`\n\
                             hint: use `!` for boolean negation"
                                .replace("{other}", &format!("{other}")),
                        ),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                    Type::Error
                }
            },
            UnOp::Pos | UnOp::Neg => match t {
                Type::Int => Type::Int,
                Type::Float => Type::Float,
                Type::Named(n) => {
                    if self.has_bound(&n, &zz_span_ast::ast::TraitBound::Num) {
                        Type::Named(n)
                    } else {
                        let mut diag = DiagKind::GenericBoundViolation {
                            ty: n.clone(),
                            bound: "Num".into(),
                            span,
                            custom_message: Some(format!(
                                "generic parameter `{n}` needs a `Num` bound for `{}`; write `func ...<{n}: Num>`",
                                op.symbol()
                            )),
                        }
                        .into_raw();
                        diag.span = Some(span);
                        self.errors.push(diag);
                        Type::Int
                    }
                }
                Type::Var(id) => {
                    self.unifier.bind(id, Type::Int);
                    Type::Int
                }
                other => {
                    let mut diag = DiagKind::InvalidOperandForUnaryOperator {
                        op: "-".into(),
                        ty: format!("{other}"),
                        span,
                        custom_message: Some(format!("cannot negate a value of type `{other}`")),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                    Type::Int
                }
            },
        }
    }

    fn check_binary(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> Type {
        match op {
            BinOp::And | BinOp::Or => {
                let lt = self.check_expr(left);
                let lhint = match left {
                    Expr::Str { value, .. } if Self::looks_like_glob(value) => Some(value.as_str()),
                    _ => None,
                };
                self.ensure_bool(lt, left.span(), lhint);
                let rt = self.check_expr(right);
                let rhint = match right {
                    Expr::Str { value, .. } if Self::looks_like_glob(value) => Some(value.as_str()),
                    _ => None,
                };
                self.ensure_bool(rt, right.span(), rhint);
                Type::Bool
            }
            BinOp::Elvis => {
                let lt = self.check_expr(left);
                let lt_resolved = self.unifier.resolve(&lt);
                let rt = self.check_expr(right);
                let rt_resolved = self.unifier.resolve(&rt);
                match lt_resolved {
                    Type::Option(inner) => {
                        if let Err(e) = self.unifier.unify(&inner, &rt_resolved) {
                            self.report_mismatch(e, span);
                        }
                        *inner
                    }
                    Type::Result(inner, _err) => {
                        if let Err(e) = self.unifier.unify(&inner, &rt_resolved) {
                            self.report_mismatch(e, span);
                        }
                        *inner
                    }
                    _ => {
                        if let Err(e) = self.unifier.unify(&lt, &rt) {
                            self.report_mismatch(e, span);
                        }
                        lt
                    }
                }
            }
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge => {
                use zz_span_ast::ast::TraitBound;
                let lt = self.check_expr(left);
                let lt = self.unifier.resolve(&lt);
                let rt = self.check_expr(right);
                let rt = self.unifier.resolve(&rt);
                // Which bound does this comparison require?
                let needed = match op {
                    BinOp::Eq | BinOp::Ne => TraitBound::Eq,
                    _ => TraitBound::Ord,
                };
                // Reject int/float mixed comparisons with a helpful message.
                match (&lt, &rt) {
                    (Type::Int, Type::Float) | (Type::Float, Type::Int) => {
                        let (from, to, cast_fn) = if matches!(&lt, Type::Int) {
                            (lt.clone(), rt.clone(), "float")
                        } else {
                            (lt.clone(), rt.clone(), "int")
                        };
                        let mut diag = DiagKind::CannotCompareDifferentTypes {
                            left: format!("{lt}"),
                            right: format!("{rt}"),
                            span,
                            custom_message: Some(format!(
                                "cannot compare `{}` with `{}`. Use `{cast_fn}(x)` to cast",
                                lt, rt
                            )),
                        }
                        .into_raw();
                        diag.span = Some(span);
                        diag = diag
                            .with_secondary(zz_diag_core::SecondaryLabel {
                                span: left.span(),
                                message: "left operand: `{from}` here".to_string(),
                            })
                            .with_secondary(zz_diag_core::SecondaryLabel {
                                span: right.span(),
                                message: "right operand: `{to}` here".to_string(),
                            });
                        diag = diag.with_note(format!(
                            "cast `{from}` to `{to}` with `{cast_fn}(...)` on the mismatched side"
                        ));
                        self.errors.push(diag);
                        Type::Bool
                    }
                    // Generic operands: allowed only when the parameter
                    // carries the required bound (`Eq` for ==/!=, `Ord` for
                    // ordering). The concrete type is pinned at the call site.
                    (Type::Named(a), Type::Named(b)) if a == b => {
                        if self.has_bound(a, &needed) {
                            Type::Bool
                        } else {
                            let mut diag = DiagKind::GenericBoundViolation {
                            ty: a.clone(),
                            bound: needed.name().to_string(),
                            span,
                            custom_message: Some(format!(
                                "generic parameter `{a}` needs a `{}` bound for `{}`; write `func ...<{a}: {}`",
                                needed.name(),
                                    op.symbol(),
                                    needed.name()
                                )),
                            }
                            .into_raw();
                            diag.span = Some(span);
                            self.errors.push(diag);
                            Type::Bool
                        }
                    }
                    (Type::Named(n), _) | (_, Type::Named(n)) => {
                        if self.has_bound(n, &needed) {
                            Type::Bool
                        } else {
                            let mut diag = DiagKind::GenericBoundViolation {
                                ty: n.clone(),
                                bound: needed.name().to_string(),
                                span,
                                custom_message: Some(format!(
                                    "generic parameter `{n}` needs a `{}` bound for `{}`; write `func ...<{n}: {}`",
                                    needed.name(),
                                    op.symbol(),
                                    needed.name()
                                )),
                            }
                            .into_raw();
                            diag.span = Some(span);
                            self.errors.push(diag);
                            Type::Bool
                        }
                    }
                    (Type::Var(_), t) => {
                        self.unifier.bind_var(&lt, t.clone());
                        Type::Bool
                    }
                    (t, Type::Var(_)) => {
                        self.unifier.bind_var(&rt, t.clone());
                        Type::Bool
                    }
                    _ => {
                        if let Err(e) = self.unifier.unify(&rt, &lt) {
                            self.report_mismatch(e, span);
                        }
                        Type::Bool
                    }
                }
            }
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem | BinOp::Pow => {
                self.check_arith(op, left, right, span)
            }
            BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                self.check_bitwise(op, left, right, span)
            }
        }
    }

    /// Bitwise operators are strictly `(int, int) -> int`. Unlike
    /// [`Self::check_arith`] there is no float promotion, no string
    /// overload, and no generic `Num` path — a float bit-pattern op is
    /// almost always a bug, so it is a hard error with a cast hint.
    fn check_bitwise(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> Type {
        let lt = self.check_expr(left);
        let lt = self.unifier.resolve(&lt);
        let rt = self.check_expr(right);
        let rt = self.unifier.resolve(&rt);
        match (&lt, &rt) {
            (Type::Int, Type::Int) => Type::Int,
            // Inference variables default to int (bitwise pins them).
            (Type::Var(_), Type::Int) => {
                self.unifier.bind_var(&lt, Type::Int);
                Type::Int
            }
            (Type::Int, Type::Var(_)) => {
                self.unifier.bind_var(&rt, Type::Int);
                Type::Int
            }
            (Type::Var(_), Type::Var(_)) => {
                self.unifier.bind_var(&lt, Type::Int);
                self.unifier.bind_var(&rt, Type::Int);
                Type::Int
            }
            _ => {
                // `Error` (earlier failure) and `Never` (divergent,
                // unreachable operand) suppress cascading errors —
                // same convention as `check_arith`.
                if !matches!(
                    (&lt, &rt),
                    (Type::Error, _) | (_, Type::Error) | (Type::Never, _) | (_, Type::Never)
                ) {
                    let mut diag = DiagKind::InvalidOperandForUnaryOperator {
                        op: op.symbol().to_string(),
                        ty: format!("`{lt}` and `{rt}`"),
                        span,
                        custom_message: Some(format!(
                            "bitwise `{}` requires `int` operands, found `{lt}` and `{rt}`\n\
                             hint: use `int(x)` to cast, `&&`/`||` for boolean logic",
                            op.symbol()
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    let left_not_int = !matches!(&lt, Type::Int | Type::Var(_));
                    let right_not_int = !matches!(&rt, Type::Int | Type::Var(_));
                    if left_not_int && right_not_int {
                        diag = diag.with_note("cast both operands to `int` with `int(...)`");
                    } else if left_not_int {
                        diag = diag.with_note("cast the left operand to `int` with `int(...)`");
                    } else if right_not_int {
                        diag = diag.with_note("cast the right operand to `int` with `int(...)`");
                    }
                    self.errors.push(diag);
                }
                Type::Error
            }
        }
    }

    fn check_arith(&mut self, op: BinOp, left: &Expr, right: &Expr, span: Span) -> Type {
        use zz_span_ast::ast::TraitBound;
        let lt = self.check_expr(left);
        let lt = self.unifier.resolve(&lt);
        let rt = self.check_expr(right);
        let rt = self.unifier.resolve(&rt);
        match (&lt, &rt) {
            (Type::Int, Type::Int) => {
                // Sherlock: a literal zero divisor always traps at runtime —
                // fail at check time with the exact spot instead (#250-area).
                // Float division is excluded (`1.0 / 0.0` is `inf`, not an error).
                if matches!(op, BinOp::Div | BinOp::Rem) {
                    if let Expr::Int { value: 0, .. } = right {
                        let what = if op == BinOp::Div {
                            "division"
                        } else {
                            "remainder"
                        };
                        let mut diag = DiagKind::DivisionByZero {
                            span: right.span(),
                            custom_message: Some(format!(
                                "integer {what} by zero (divisor is literal `0`)"
                            )),
                        }
                        .into_raw();
                        diag.span = Some(right.span());
                        self.errors.push(diag);
                        return Type::Error;
                    }
                }
                Type::Int
            }
            (Type::Str, Type::Str) if op == BinOp::Add => Type::Str,
            // Array concat: `[T] + [T] -> [T]`. Element types must match
            // exactly ([int] + [str] is a hard error; cast one side first).
            // An inference-var element (`[]`) unifies with the concrete side.
            (Type::Array(a), Type::Array(b)) if op == BinOp::Add => {
                self.check_array_concat(a, b, span)
            }
            (Type::Int, Type::Float) | (Type::Float, Type::Int) | (Type::Float, Type::Float) => {
                Type::Float
            }
            // Generic operands: allowed only when the parameter carries a
            // `Num` bound. The result keeps the generic type; the concrete
            // type is pinned at the call site via instantiation.
            (Type::Named(a), Type::Named(b)) if a == b => {
                if self.has_bound(a, &TraitBound::Num) {
                    Type::Named(a.clone())
                } else {
                    let mut diag = DiagKind::GenericBoundViolation {
                        ty: a.clone(),
                        bound: "Num".into(),
                        span,
                        custom_message: Some(format!(
                            "generic parameter `{a}` needs a `Num` bound for `{}`; write `func ...<{a}: Num>`",
                            op.symbol()
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                    Type::Error
                }
            }
            (Type::Named(a), Type::Named(b)) => {
                let mut diag = DiagKind::TypeMismatch {
                    expected: format!("`{a}`"),
                    found: format!("`{b}`"),
                    context: Some(format!("cannot apply `{}`", op.symbol())),
                    expected_span: None,
                    found_span: Some(span),
                    custom_message: Some(format!(
                        "cannot apply `{}` to `{a}` and `{b}`: distinct generic parameters\n\
                         hint: use the same type parameter (`x: T, y: T`) or a concrete type",
                        op.symbol()
                    )),
                }
                .into_raw();
                diag.span = Some(span);
                self.errors.push(diag);
                Type::Error
            }
            (Type::Named(n), t) | (t, Type::Named(n))
                if self.has_bound(n, &TraitBound::Num) && matches!(t, Type::Int | Type::Float) =>
            {
                Type::Named(n.clone())
            }
            (Type::Named(n), Type::Var(_)) | (Type::Var(_), Type::Named(n)) => {
                if self.has_bound(n, &TraitBound::Num) {
                    Type::Named(n.clone())
                } else {
                    let mut diag = DiagKind::GenericBoundViolation {
                        ty: n.clone(),
                        bound: "Num".to_string(),
                        span,
                        custom_message: Some(format!(
                            "generic parameter `{n}` needs a `Num` bound for `{}`; write `func ...<{n}: Num>`",
                            op.symbol()
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                    Type::Error
                }
            }
            (Type::Var(_), t) => {
                self.unifier.bind_var(&lt, t.clone());
                t.clone()
            }
            (t, Type::Var(_)) => {
                self.unifier.bind_var(&rt, t.clone());
                t.clone()
            }
            // An unresolved empty container (`n := []` → `Array(Var)`, `{}`
            // → `Dict(Var, Var)`) used in arithmetic cannot meaningfully be
            // added to a number — the real problem is that `n`'s type is
            // unknown. Don't hard-error here; record the arithmetic usage so
            // the deferred Z0071 hint (module end) can suggest a concrete
            // type such as `n: int = []`.
            (Type::Array(inner), _) | (_, Type::Array(inner))
                if matches!(inner.as_ref(), Type::Var(_)) =>
            {
                self.record_arith_usage(left, right);
                Type::Int
            }
            (Type::Dict(k, v), _) | (_, Type::Dict(k, v))
                if matches!((k.as_ref(), v.as_ref()), (Type::Var(_), Type::Var(_))) =>
            {
                self.record_arith_usage(left, right);
                Type::Int
            }
            (a, b) => {
                // `Error` (earlier failure) and `Never` (divergent,
                // unreachable operand) both suppress cascading errors.
                if !matches!(
                    (&a, &b),
                    (Type::Error, _) | (_, Type::Error) | (Type::Never, _) | (_, Type::Never)
                ) {
                    let mut diag = DiagKind::TypeMismatch {
                        expected: format!("`{}`", a),
                        found: format!("`{}`", b),
                        context: Some(format!("cannot apply `{}`", op.symbol())),
                        expected_span: None,
                        found_span: Some(span),
                        custom_message: Some(format!(
                            "cannot apply `{}` to `{}` and `{}`",
                            op.symbol(),
                            a,
                            b
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    // Suggest the conversion matching the other operand (#247).
                    let conv = match (&a, &b) {
                        (Type::Str, Type::Int) | (Type::Int, Type::Str) => Some("str"),
                        (Type::Str, Type::Float) | (Type::Float, Type::Str) => Some("str"),
                        (Type::Str, Type::Bool) | (Type::Bool, Type::Str) => Some("str"),
                        (Type::Int, Type::Float) | (Type::Float, Type::Int) => Some("float"),
                        _ => None,
                    };
                    if let Some(f) = conv {
                        diag = diag
                            .with_note(format!("use {f}(x) to convert, or \"{{x}}\"-format it"));
                    }
                    self.errors.push(diag);
                }
                Type::Error
            }
        }
    }

    /// Record arithmetic usage for bare-identifier operands, so the deferred
    /// Z0071 hint can suggest a concrete type. Handles both `Expr::Ident` and
    /// namespaced `Expr::Path` (e.g. `n_empty.n`) that standalone-file checks
    /// produce, recording under the bare name.
    fn record_arith_usage(&mut self, left: &Expr, right: &Expr) {
        for expr in [left, right] {
            let name = match expr {
                Expr::Ident { name, .. } => Some(name.clone()),
                Expr::Path { parts, .. } => parts.last().cloned(),
                _ => None,
            };
            if let Some(name) = name {
                if !name.is_empty() {
                    self.record_usage(&name, UsageUsage::Arithmetic);
                }
            }
        }
    }

    /// Type-check array concatenation `[T] + [U]`: element types must match
    /// exactly, or one side can be unified with the other. Reports an error
    /// with cast hints when element types differ.
    fn check_array_concat(&mut self, a: &Type, b: &Type, span: Span) -> Type {
        let ea = self.unifier.resolve(a);
        let eb = self.unifier.resolve(b);
        match (&ea, &eb) {
            (Type::Var(_), Type::Var(_)) => {
                // Both sides unknown — can't pin element type yet.
                Type::Array(Box::new(self.unifier.fresh_var_at(span, "concat element")))
            }
            (Type::Var(_), concrete) => {
                self.unifier.bind_var(a, concrete.clone());
                Type::Array(Box::new(concrete.clone()))
            }
            (concrete, Type::Var(_)) => {
                self.unifier.bind_var(b, concrete.clone());
                Type::Array(Box::new(concrete.clone()))
            }
            (_, _) if ea == eb => Type::Array(Box::new(ea)),
            (a2, b2) => {
                let mut diag = DiagKind::TypeMismatch {
                    expected: format!("[{a2}]"),
                    found: format!("[{b2}]"),
                    context: Some("cannot apply `+`".to_string()),
                    expected_span: None,
                    found_span: Some(span),
                    custom_message: Some(format!(
                        "cannot apply `+` to `[{a2}]` and `[{b2}]`: element types differ\n\
                         hint: cast one side so both arrays share an element type",
                    )),
                }
                .into_raw();
                diag.span = Some(span);
                diag = diag.with_note(format!(
                    "cast `[{a2}]` to `[{b2}]` or `[{b2}]` to `[{a2}]` with `{b2}(...)` / `{a2}(...)`"
                ));
                self.errors.push(diag);
                Type::Error
            }
        }
    }

    /// True when a `head.method(args)` call must be read as a method call
    /// even though `head.method` also names a seeded free function: the
    /// head is a genuine local value, the direct reading is already
    /// impossible (fewer args than its minimum), and the method reading
    /// fits with a receiver type matching the first parameter. Because
    /// diversion requires the direct reading to fail, previously-passing
    /// programs are untouched by construction.
    ///
    /// Motivating case: `db.exec(sql)` with a *local* `db` must not match
    /// the seeded `db.exec` free function at full arity (which rejects
    /// the receiver-implicit form); a top-level `db` instead resolves
    /// through the module-namespace path and is unaffected, as are all
    /// qualified module calls (their heads never live in value scope).
    fn method_shadow_call(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        named: &[(Ident, Expr)],
    ) -> bool {
        let Expr::Path { parts, .. } = callee else {
            return false;
        };
        if parts.len() != 2 {
            return false;
        }
        let Some(sig) = zz_checker_core::lookup_std(&self.funcs, &parts.join(".")).cloned() else {
            return false;
        };
        // The head must be a real local binding — module namespaces never
        // live in value scope. Walk scopes directly: `lookup_opt` would
        // also match the `joined` function entry itself.
        if !self.env.iter().rev().any(|s| s.contains_key(&parts[0])) {
            return false;
        }
        if sig.params.is_empty() {
            return false;
        }
        let provided = args.len() + named.len();
        let total = sig.params.len();
        let direct_min = total - sig.has_default.iter().filter(|&&d| d).count();
        // Divert only when the direct reading already fails...
        if provided >= direct_min {
            return false;
        }
        // ...and the method reading fits: within the non-receiver arity
        // window, with a receiver type matching the first parameter.
        // Compared structurally (no unification): binding inference vars
        // here could leak across the two readings.
        let method_total = total - 1;
        if provided > method_total {
            return false;
        }
        let method_min = method_total - sig.has_default.iter().skip(1).filter(|&&d| d).count();
        if provided < method_min {
            return false;
        }
        let recv_t = self
            .env
            .iter()
            .rev()
            .find_map(|s| s.get(&parts[0]).cloned())
            .map(|t| self.unifier.resolve(&t));
        let first_t = self.unifier.resolve(&sig.params[0].1);
        recv_t.is_some_and(|r| r == first_t)
    }

    /// True when a named receiver type carries its own `impl` method
    /// called `method`. `impl W { func get(self) }` registers `W.get`, so
    /// this is the dot-call form's own definition: it outranks a
    /// same-named receiver-implicit free function (`get(w)`), which keeps
    /// dot syntax from silently binding the free function and leaving the
    /// method unreachable (#500). The free function stays callable by
    /// name, so neither form is lost.
    fn receiver_impl_method(&self, recv: &Type, method: &str) -> bool {
        // Resolve first: a top-level binding's recorded type can still be a
        // unification variable at its use site, and reading the raw type
        // would silently skip the receiver's own method.
        let recv = self.unifier.resolve_deep(recv);
        match &recv {
            Type::Struct(name, _) | Type::Enum(name, _) => {
                zz_checker_core::lookup_std(&self.funcs, &format!("{name}.{method}")).is_some()
            }
            _ => false,
        }
    }

    /// Table-driven removed/renamed stdlib API check (see [`REMOVED_APIS`]).
    /// Returns `Some(type)` when `name` is a removed API — after checking its
    /// args (so nested errors surface) and reporting the rename hint — else
    /// `None`, so normal unknown-callee diagnostics proceed.
    fn check_removed_api(
        &mut self,
        name: &str,
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
    ) -> Option<Type> {
        check_call::check_call_removed_api(self, name, args, named, span)
    }

    /// Handle `print`/`println` builtin calls: variadic, checks each argument,
    /// warns about bare function values passed as arguments. Returns `Some(Unit)`
    /// if `name` is a print builtin and no local shadows it, `None` otherwise.
    fn check_call_print_builtin(
        &mut self,
        name: &str,
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
        node_id: NodeId,
    ) -> Option<Type> {
        check_call::check_call_print_builtin(self, name, args, named, span, node_id)
    }

    /// Handle a `Field` callee (`obj.method(...)`): type-check the receiver,
    /// resolve the method signature against the receiver's type (builtins,
    /// struct/enum impls, embedded promotion), lint HTTP route/param usage,
    /// and delegate to `check_method_call`. Returns `Some(type)` if a method
    /// was dispatched, `None` to fall through to direct-name handling.
    fn check_call_field_callee(
        &mut self,
        obj: &Expr,
        method: String,
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
        node_id: NodeId,
    ) -> Option<Type> {
        check_call::check_call_field_callee(self, obj, method, args, named, span, node_id)
    }

    /// Resolve a method signature for a typed receiver by looking up
    /// `TypeName.method` in the stdlib table. Covers scalars, Option/Result,
    /// Array/Bytes, Str, Response, Http*, net, json, sqlz, chan, task,
    /// opaque tags, structs, and enums.
    fn resolve_method_sig(&self, recv_t: &Type, method: &str) -> Option<zz_checker_core::FuncSig> {
        check_call::lookup_method_sig(self, recv_t, method).map(|(_, sig, _)| sig)
    }

    fn check_call(
        &mut self,
        callee: &Expr,
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
        node_id: NodeId,
    ) -> Type {
        check_call::check_call_expr(self, callee, args, named, span, node_id)
    }

    /// Check that the given positional and named arguments match the parameter
    /// types.  `has_default` indicates which trailing parameters have defaults;
    /// callers may omit those.
    fn check_method_call(&mut self, call: &MethodCall<'_>) -> Type {
        let (ps, ret, subs) = self.instantiate(call.sig);
        if ps.is_empty() {
            let mut diag = DiagKind::MethodTakesNoArguments {
                method: call.method.to_string(),
                span: call.span,
                custom_message: None,
            }
            .into_raw();
            diag.span = Some(call.span);
            self.errors.push(diag);
            return Type::Unit;
        }
        if let Some(promoted) = &call.promoted_recv {
            if let Err(e) = self.unifier.unify(promoted, &ps[0]) {
                self.report_mismatch(e, call.span);
            }
        } else if let Err(e) = self.unifier.unify(call.recv_t, &ps[0]) {
            self.report_mismatch(e, call.span);
        }
        self.check_args_against(
            Some(call.method),
            &call.sig.params[1..]
                .iter()
                .map(|(n, _)| n.clone())
                .collect::<Vec<_>>(),
            &ps[1..],
            &[],
            call.args,
            call.named,
            call.span,
        );
        self.defer_bounds(call.sig, &subs, call.span);
        if let Some(target) = call.target {
            if call.node_id.0 != 0 {
                let type_args = call
                    .sig
                    .generics
                    .iter()
                    .map(|g| subs.get(g).cloned().unwrap_or(Type::Unit))
                    .collect();
                self.record_resolution(
                    call.node_id,
                    Resolution::MethodTarget {
                        target: target.to_string(),
                        trait_id: call.trait_id.map(str::to_string),
                        impl_id: call.impl_id.map(str::to_string),
                        type_args,
                    },
                );
            }
        }
        ret
    }

    /// Short display name for call diagnostics: `math.sin` → `sin`.
    fn short_name(name: &str) -> &str {
        name.rsplit('.').next().unwrap_or(name)
    }

    /// Sherlock notes for an argument/parameter mismatch: name the
    /// parameter and its expected type so the error points at the fix,
    /// not just the conflict. Placeholder names (`_0`, from `func`
    /// values) still show the type.
    fn param_mismatch_notes(param_names: &[String], ps: &[Type], i: usize) -> Vec<String> {
        match (param_names.get(i), ps.get(i)) {
            (Some(name), Some(ty)) => {
                let mut notes = vec![format!("parameter `{name}` expects `{ty}`")];
                // Show the full expected signature so callers using named
                // arguments can see every parameter at once (#713).
                if ps.len() > 1 {
                    let sig: String = param_names
                        .iter()
                        .zip(ps.iter())
                        .map(|(n, t)| format!("{n}: {t}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    notes.push(format!("expected signature: {sig}"));
                }
                notes
            }
            _ => Vec::new(),
        }
    }

    // Eight args is the honest shape here (callee + params + args + span);
    // a struct would churn every call site for no checking benefit.
    #[allow(clippy::too_many_arguments)]
    fn check_args_against(
        &mut self,
        callee: Option<&str>,
        param_names: &[String],
        ps: &[Type],
        has_default: &[bool],
        args: &[Expr],
        named: &[(Ident, Expr)],
        span: Span,
    ) {
        if check_call_args::check_arg_count(
            self,
            callee,
            param_names,
            ps,
            has_default,
            args,
            named,
            span,
        ) {
            return;
        }

        let total_params = ps.len();
        let mut slots: Vec<Option<&Expr>> = vec![None; total_params];

        if check_call_args::assign_positional_slots(self, total_params, args, &mut slots) {
            return;
        }

        if check_call_args::check_named_args(self, param_names, named, &mut slots) {
            return;
        }

        check_call_args::check_filled_slots(self, param_names, ps, &slots);
    }

    /// Compile-time SQL verification for `db.query(sql)` / `db.exec(sql)`.
    ///
    /// The SQL arg is normally an interpolated string (`Fmt`): static text
    /// segments stay in the prepared statement, `{expr}` segments become
    /// `?N` bound parameters. This check ensures every bound expr is a
    /// bindable scalar (int/float/str/bool) and rejects format specs
    /// (`{x:.2f}` would render client-side, breaking parameterization).
    /// Static text is scanned for balanced quotes/parens as a cheap
    /// syntax sanity check; full schema verification happens at runtime
    /// against the live connection.
    fn verify_sql_params(&mut self, sql_arg: &Expr, span: Span) {
        let parts = match sql_arg {
            Expr::Fmt { parts, .. } => Some(parts.clone()),
            Expr::Str { .. } => None,
            Expr::Paren { expr, .. } => match expr.as_ref() {
                Expr::Fmt { parts, .. } => Some(parts.clone()),
                Expr::Str { .. } => None,
                _ => {
                    let at = self.check_expr(sql_arg);
                    if let Err(e) = self.unifier.unify(&at, &Type::Str) {
                        self.report_mismatch(e, sql_arg.span());
                    }
                    return;
                }
            },
            _ => {
                let at = self.check_expr(sql_arg);
                if let Err(e) = self.unifier.unify(&at, &Type::Str) {
                    self.report_mismatch(e, sql_arg.span());
                }
                return;
            }
        };
        let Some(parts) = parts else { return };
        let mut static_text = String::new();
        for part in &parts {
            match part {
                FmtPart::Text(t) => static_text.push_str(t),
                FmtPart::Expr(e, spec) => {
                    if let Some(s) = spec {
                        let mut diag = DiagKind::UnknownParameter {
                            name: s.clone(),
                            span: e.span(),
                            custom_message: Some(format!(
                                "format spec `:{s}` not allowed in SQL interpolation; use plain `{{...}}` so the value is bound as a parameter"
                            )),
                        }
                        .into_raw();
                        diag.span = Some(e.span());
                        self.errors.push(diag);
                    }
                    let bt = self.check_expr(e);
                    let rt = self.unifier.resolve(&bt);
                    match rt {
                        Type::Int
                        | Type::Float
                        | Type::Str
                        | Type::Bool
                        | Type::Var(_)
                        | Type::Error => {}
                        other => {
                            let mut diag = DiagKind::TypeMismatch {
                                expected: "int, float, str, or bool".into(),
                                found: format!("`{other}`"),
                                context: None,
                                expected_span: None,
                                found_span: Some(e.span()),
                                custom_message: Some(format!(
                                    "SQL parameter must be int, float, str, or bool, found `{other}`"
                                )),
                            }.into_raw();
                            diag.span = Some(e.span());
                            self.errors.push(diag);
                        }
                    }
                }
            }
        }
        if let Some(msg) = check_sql_static(&static_text) {
            let mut diag = DiagKind::TypeMismatch {
                expected: "valid SQL".into(),
                found: msg.clone(),
                context: None,
                expected_span: None,
                found_span: Some(span),
                custom_message: Some(msg),
            }
            .into_raw();
            diag.span = Some(span);
            self.errors.push(diag);
        }
    }

    /// `expected_params`: when a closure is passed to a function with a
    /// known signature, the caller can provide the expected parameter types
    /// here. For each unannotated param, if an expected type exists, the
    /// fresh var is unified with it *before* checking the body — so the
    /// body sees known param types and can resolve method calls (e.g.
    /// `tx.exec(...)` when `tx: Db`).
    fn check_closure(
        &mut self,
        params: &[Param],
        ret_ty: Option<&Ty>,
        body: &Expr,
        _span: Span,
        expected_params: Option<&[Type]>,
    ) -> Type {
        self.push_scope();
        // Phase 1: reset inference context for this closure body.
        self.infer_ctxt.vars.clear();
        self.infer_ctxt.obligations.clear();
        self.infer_ctxt.snapshot_stack.clear();
        let mut ptypes = Vec::new();
        for (i, p) in params.iter().enumerate() {
            let ty = match &p.ty {
                Some(t) => {
                    let gens = self.current_generics.clone();
                    self.ast_to_type(t, &gens)
                }
                None => {
                    // Record the parameter as the variable's origin: `f := |x| x`
                    // then reports "cannot infer the type of `f`" alongside a
                    // label on `x`, not just on the whole declaration.
                    let fv = self.unifier.fresh_var_at(p.name.span, "closure parameter");
                    if let Some(ep) = expected_params.and_then(|eps| eps.get(i)) {
                        // Bind the fresh var to the expected type so the
                        // body can resolve method calls on known types.
                        if let Err(e) = self.unifier.unify(&fv, ep) {
                            self.report_mismatch(e, p.span);
                        }
                    }
                    fv
                }
            };
            // Closure parameters are dictated by the callee's signature
            // (`.route(..., |req| ...)`, `map(|x| ...)`): they cannot be
            // removed, so an unread one is not a mistake worth warning
            // about. Named-function parameters keep the warning.
            self.define_binding_at(&p.name.name, ty.clone(), p.name.span, false);
            ptypes.push(ty);
        }
        // Allow `return` inside closures — same semantics as named functions.
        // `try` inside a closure without an explicit `-> Result/Option`
        // annotation is a compile error (innermost enclosing scope rule).
        if ret_ty.is_none() && Self::expr_contains_try(body) {
            let mut diag = DiagKind::CannotUseQuestionMarkHere {
                span: body.span(),
                custom_message: Some("closure must declare `-> Result<T, E>` to use `try`".into()),
            }
            .into_raw();
            diag.span = Some(body.span());
            self.errors.push(diag);
        }
        let ret_var = self.unifier.fresh_var_at(body.span(), "closure return");
        let prev_ret = self.current_ret.replace(ret_var.clone());
        let prev_ret_span = std::mem::replace(&mut self.current_ret_span, ret_ty.map(|t| t.span));
        let prev_tail = std::mem::replace(&mut self.tail_is_value, true);
        let bt = self.check_expr(body);
        // D4 R1: check-then-act on state variables within this closure body.
        if let Expr::Block(b) = body {
            crate::check_stmt::check_r1_in_block(self, b);
            let z19 = crate::check_stmt::check_z0019_in_block(self, b);
            self.errors.extend(z19);
        }
        self.tail_is_value = prev_tail;
        self.current_ret = prev_ret;
        self.current_ret_span = prev_ret_span;
        self.pop_scope();
        // Unify body type with the return var (from any `return` statements).
        if let Err(e) = self.unifier.unify(&ret_var, &bt) {
            self.report_mismatch(e, body.span());
        }
        let mut resolved_ret = self.unifier.resolve(&ret_var);
        // If a return type annotation is provided, unify it with the inferred return type.
        if let Some(ann) = ret_ty {
            let gens = self.current_generics.clone();
            let ann_type = self.ast_to_type(ann, &gens);
            if let Err(e) = self.unifier.unify(&ann_type, &resolved_ret) {
                self.report_mismatch(e, ann.span);
            }
            resolved_ret = self.unifier.resolve(&ann_type);
        }
        // Phase 1: default unresolved integer literals to `int`.
        for vd in &self.infer_ctxt.vars {
            if vd.origin.reason == "integer literal" {
                if let Type::Var(id) = &vd.value {
                    if let Some(default) = &vd.default {
                        self.unifier.bind_if_unresolved(*id, default.clone());
                    }
                }
            }
        }
        Type::Func(ptypes, Box::new(resolved_ret))
    }

    /// Innermost span of a match-guard subexpression the native backend
    /// cannot lower (`None` when the whole guard is in the scalar subset:
    /// idents, paths, int/float/bool literals, and binary/unary/paren
    /// combinations). Native guard lowering folds anything else to a
    /// constant while the VM evaluates it fully — a silent engine
    /// divergence the caller turns into a loud check-time error.
    fn native_unsupported_guard(e: &Expr) -> Option<Span> {
        match e {
            Expr::Ident { .. }
            | Expr::Path { .. }
            | Expr::Int { .. }
            | Expr::Float { .. }
            | Expr::Bool { .. } => None,
            Expr::Paren { expr, .. } => Self::native_unsupported_guard(expr),
            Expr::Unary { expr, .. } => Self::native_unsupported_guard(expr),
            Expr::Binary { left, right, .. } => Self::native_unsupported_guard(left)
                .or_else(|| Self::native_unsupported_guard(right)),
            _ => Some(e.span()),
        }
    }

    fn check_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[zz_span_ast::ast::MatchArm],
        span: Span,
    ) -> Type {
        let st = self.check_expr(scrutinee);
        let st = self.unifier.resolve(&st);
        self.check_exhaustive(&st, arms, span);
        let mut result: Option<Type> = None;
        let mut saw_arm = false;
        for arm in arms {
            saw_arm = true;
            self.push_scope();
            self.bind_pattern(&arm.pat, &st);
            // Check match guard: must resolve to bool
            if let Some(ref guard) = arm.guard {
                let gt = self.check_expr(guard);
                if let Err(e) = self.unifier.unify(&gt, &Type::Bool) {
                    self.report_mismatch(e, guard.span());
                } else if let Some(bad) = Self::native_unsupported_guard(guard) {
                    // Native builds lower guards to raw C scalars (idents,
                    // paths, scalar literals, binary/unary/paren combos).
                    // Anything else degrades to a constant there while the
                    // VM evaluates it fully — a silent engine divergence.
                    // Reject loudly so both engines agree.
                    let mut diag = DiagKind::MatchGuardNotNativeEvaluatable {
                        span: bad,
                        custom_message: Some(
                            "match guard uses an expression native builds cannot evaluate".into(),
                        ),
                    }
                    .into_raw();
                    diag.span = Some(bad);
                    diag = diag.with_note(
                        "hint: guards support pattern bindings, literals, and operators only; move calls, strings, or field access into the arm body with if/else",
                    );
                    self.errors.push(diag);
                }
            }
            let bt = match result.as_ref() {
                // Propagate the accumulated result type as an expectation so
                // integer literals in later arms bind to it (e.g. `if c { 1.0 } else { 1 }`).
                Some(expected) => {
                    self.check_expr_expect(&arm.body, &Expectation::HasType(expected.clone()), None)
                }
                None => self.check_expr(&arm.body),
            };
            self.pop_scope();
            // Sherlock: a bare `match` statement discards the match
            // value, and bare arm bodies never pass through `Stmt::Expr`
            // — warn here when an arm yields a discarded `Result` or
            // `Option`. Block arm bodies are covered by the normal
            // statement path (`direct_discard` is statement-level, so
            // used positions like call args stay silent).
            if self.direct_discard && !matches!(arm.body, Expr::Block(_)) {
                self.warn_if_discarded(&arm.body, &bt);
            }
            // `break`/`continue` arms diverge (never produce a value),
            // so they don't constrain the match's result type. Arms that
            // diverge via `return` (`Never`) vanish from the join the
            // same way: only arms that can yield values constrain each
            // other (join(Never, T) = T).
            if matches!(arm.body, Expr::Break { .. } | Expr::Continue { .. }) {
                continue;
            }
            if matches!(self.unifier.resolve(&bt), Type::Never) {
                continue;
            }
            match &result {
                Some(r) => {
                    // check_expr_expect already unified bt with r above.
                    // Check for union member violations (heterogeneous literals).
                    if let Some((member, expected)) = find_union_violation(self, &bt, r) {
                        let bt_r = self.unifier.resolve_deep(&bt);
                        let r_r = self.unifier.resolve_deep(r);
                        let mut notes = Vec::new();
                        notes.push(format!(
                            "match arm element `{member}` does not fit expected type `{expected}`"
                        ));
                        notes.push(format!(
                            "to fix: convert `{member}` to `{expected}`, or change the match result type to `{bt_r}`"
                        ));
                        let e = UnifyError {
                            message: "type mismatch".into(),
                            left: bt_r.to_string(),
                            right: r_r.to_string(),
                            context: None,
                            left_span: None,
                            right_span: Some(arm.body.span()),
                            left_ty: Box::new(bt_r),
                            right_ty: Box::new(r_r),
                        };
                        self.report_mismatch_with_notes(e, arm.body.span(), notes);
                    }
                }
                None => result = Some(bt),
            }
        }
        // No arms (rejected by exhaustiveness above, but be total):
        // keep the old unit type. Arms that all diverge yield Never.
        if !saw_arm {
            return Type::Unit;
        }
        result.unwrap_or(Type::Never)
    }

    fn check_try(&mut self, expr: &Expr, span: Span) -> Type {
        let ot = self.check_expr(expr);
        let ot = self.unifier.resolve(&ot);
        let ret = match &self.current_ret {
            Some(r) => self.unifier.resolve(r),
            None => {
                let mut diag = DiagKind::CannotUseQuestionMarkHere {
                    span,
                    custom_message: Some(
                        "`?`/`try` can only be used inside a function returning `Result` or `Option`"
                            .into(),
                    ),
                }
                .into_raw();
                diag.span = Some(span);
                self.errors.push(diag);
                return Type::Error;
            }
        };
        match ot {
            Type::Option(t) => match &ret {
                Type::Option(_) => {
                    self.try_resolutions.insert(span, None);
                    *t
                }
                Type::Var(id) => {
                    self.unifier.bind(*id, Type::Option(t.clone()));
                    self.try_resolutions.insert(span, None);
                    *t
                }
                other => {
                    let mut diag = DiagKind::CannotUseQuestionMarkHere {
                        span,
                        custom_message: Some(format!(
                            "`?` on `Option` cannot propagate through a function returning `{other}`"
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    diag = diag.with_note(format!(
                        "to use `?` here, change the return type to `Option<{t}>`"
                    ));
                    self.errors.push(diag);
                    *t
                }
            },
            Type::Result(t, e) => match &ret {
                Type::Result(_, ret_e) => {
                    let ein = self.unifier.resolve(&e);
                    let eout = self.unifier.resolve(ret_e);
                    if ein == eout {
                        // Identity conversion: zero-cost, inlined away.
                        self.try_resolutions.insert(span, None);
                        if let Err(err) = self.unifier.unify(&e, ret_e) {
                            self.report_mismatch(err, span);
                        }
                    } else if matches!(ein, Type::Var(_)) || matches!(eout, Type::Var(_)) {
                        if let Err(err) = self.unifier.unify(&e, ret_e) {
                            self.report_mismatch(err, span);
                        }
                        self.try_resolutions.insert(span, None);
                    } else {
                        // Different error types: need a `convert_to_` impl.
                        let hits = self.find_converts(&ein, &eout);
                        match hits.len() {
                            1 => {
                                self.try_resolutions
                                    .insert(span, hits.into_iter().next().unwrap_or(None));
                            }
                            0 => {
                                let mut diag = DiagKind::QuestionMarkOnNonResult {
                                    ty: format!("{ein}"),
                                    span,
                                    custom_message: Some(format!(
                                        "no conversion path from `{ein}` to `{eout}`"
                                    )),
                                }
                                .into_raw();
                                diag.span = Some(span);
                                self.errors.push(diag);
                            }
                            _ => {
                                // Defensive: V1 registration rejects a second
                                // convert from the same source type, and the
                                // seeded-funcs fallback stops at the first hit,
                                // so multiple hits are currently unconstructible.
                                // Kept so a future relaxed registry still fails
                                // loudly at the `try` site per spec.
                                let mut diag = DiagKind::QuestionMarkOnNonResult {
                                    ty: format!("`{ein}` to `{eout}`"),
                                    span,
                                    custom_message: Some(format!(
                                        "no conversion path from `{ein}` to `{eout}`"
                                    )),
                                }
                                .into_raw();
                                diag.span = Some(span);
                                self.errors.push(diag);
                            }
                        }
                    }
                    *t
                }
                Type::Var(id) => {
                    self.unifier.bind(*id, Type::Result(t.clone(), e.clone()));
                    self.try_resolutions.insert(span, None);
                    *t
                }
                other => {
                    let mut diag = DiagKind::CannotUseQuestionMarkHere {
                        span,
                        custom_message: Some(format!(
                            "`?` on `Result` cannot propagate through a function returning `{other}`"
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    diag = diag.with_note(format!(
                        "to use `?` here, change the return type to `Result<{t}, {e}>`"
                    ));
                    self.errors.push(diag);
                    *t
                }
            },
            Type::Var(_) => {
                let mut diag = DiagKind::CannotUseQuestionMarkHere {
                    span,
                    custom_message: Some(
                        "cannot use `?` on a value whose type could not be inferred".into(),
                    ),
                }
                .into_raw();
                diag.span = Some(span);
                self.errors.push(diag);
                Type::Error
            }
            other => {
                let mut diag = DiagKind::CannotUseQuestionMarkHere {
                    span,
                    custom_message: Some(format!("cannot use `?` on a value of type `{other}`")),
                }
                .into_raw();
                diag.span = Some(span);
                diag = diag.with_note(format!(
                    "`?` unwraps `Result`/`Option`; `{other}` is neither — remove the `?`"
                ));
                self.errors.push(diag);
                Type::Error
            }
        }
    }

    /// True when an expression tree contains a `Try` (`?` / `try`) node.
    fn expr_contains_try(e: &Expr) -> bool {
        match e {
            Expr::Try { .. } => true,
            Expr::Binary { left, right, .. } => {
                Self::expr_contains_try(left) || Self::expr_contains_try(right)
            }
            Expr::Unary { expr, .. } => Self::expr_contains_try(expr),
            Expr::Call {
                callee,
                args,
                named,
                ..
            } => {
                Self::expr_contains_try(callee)
                    || args.iter().any(Self::expr_contains_try)
                    || named.iter().any(|(_, v)| Self::expr_contains_try(v))
            }
            Expr::Field { obj, .. } => Self::expr_contains_try(obj),
            Expr::Index { obj, index, .. } => {
                Self::expr_contains_try(obj) || Self::expr_contains_try(index)
            }
            Expr::Slice {
                obj, start, end, ..
            } => {
                Self::expr_contains_try(obj)
                    || start.as_ref().is_some_and(|s| Self::expr_contains_try(s))
                    || end.as_ref().is_some_and(|s| Self::expr_contains_try(s))
            }
            Expr::Array { elems, .. } => elems.iter().any(Self::expr_contains_try),
            Expr::Dict { entries, .. } => entries
                .iter()
                .any(|(k, v)| Self::expr_contains_try(k) || Self::expr_contains_try(v)),
            Expr::Tuple { items, .. } => items.iter().any(Self::expr_contains_try),
            Expr::If {
                cond, then, els, ..
            } => {
                Self::expr_contains_try(cond)
                    || then.stmts.iter().any(Self::stmt_contains_try)
                    || els.as_ref().is_some_and(|x| Self::expr_contains_try(x))
            }
            Expr::While { cond, body, .. } => {
                Self::expr_contains_try(cond) || body.stmts.iter().any(Self::stmt_contains_try)
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                Self::expr_contains_try(scrutinee)
                    || arms.iter().any(|a| {
                        Self::expr_contains_try(&a.body)
                            || a.guard.as_ref().is_some_and(Self::expr_contains_try)
                    })
            }
            Expr::IfLet {
                value, then, els, ..
            } => {
                Self::expr_contains_try(value)
                    || then.stmts.iter().any(Self::stmt_contains_try)
                    || els.as_ref().is_some_and(|x| Self::expr_contains_try(x))
            }
            Expr::Block(b) => b.stmts.iter().any(Self::stmt_contains_try),
            // Nested closures/fns establish their own return scope and get
            // their own `check_closure` diagnostic — don't attribute their
            // `try` to the enclosing closure.
            Expr::Closure { .. } => false,
            Expr::Fmt { parts, .. } => parts.iter().any(|p| match p {
                FmtPart::Expr(x, _) => Self::expr_contains_try(x),
                _ => false,
            }),
            Expr::Paren { expr, .. } => Self::expr_contains_try(expr),
            Expr::StructInit { fields, .. } => {
                fields.iter().any(|(_, v)| Self::expr_contains_try(v))
            }
            Expr::Variant { arg, .. } => arg.as_ref().is_some_and(|a| Self::expr_contains_try(a)),
            Expr::ListComp {
                body, iter, filter, ..
            } => {
                Self::expr_contains_try(body)
                    || Self::expr_contains_try(iter)
                    || filter.as_ref().is_some_and(|f| Self::expr_contains_try(f))
            }
            Expr::Range { start, end, .. } => {
                Self::expr_contains_try(start) || Self::expr_contains_try(end)
            }
            _ => false,
        }
    }

    fn stmt_contains_try(s: &Stmt) -> bool {
        match s {
            Stmt::Expr(e) => Self::expr_contains_try(e),
            Stmt::Decl { value, .. } => Self::expr_contains_try(value),
            Stmt::Assign { value, target, .. } => {
                Self::expr_contains_try(value) || Self::expr_contains_try(target)
            }
            Stmt::Destructure { value, .. } => Self::expr_contains_try(value),
            Stmt::Return { value, .. } => value.as_ref().is_some_and(Self::expr_contains_try),
            Stmt::For { iter, body, .. } => {
                Self::expr_contains_try(iter) || body.stmts.iter().any(Self::stmt_contains_try)
            }
            Stmt::Defer { expr, .. } => Self::expr_contains_try(expr),
            // Nested named functions/methods own their return scope.
            Stmt::Func { .. } | Stmt::Impl { .. } => false,
            _ => false,
        }
    }

    /// Find conversion impl spans from `from` to `to`.
    /// Checks the local `convert_impls` registry plus seeded `ext_methods` /
    /// `funcs` (cross-module `convert_to_` methods) so multi-file programs work.
    fn find_converts(&self, from: &Type, to: &Type) -> Vec<Option<Span>> {
        let mut out = Vec::new();
        let from_s = from.to_string();
        let to_s = to.to_string();
        for c in self.convert_impls.values() {
            if c.from == *from && c.to == *to {
                out.push(Some(c.span));
            }
        }
        if !out.is_empty() {
            return out;
        }
        // Fallback: scan merged registries for `X.convert_to_Y` with matching sig.
        let mut seen_fn = std::collections::HashSet::new();
        for ((tkey, mname), (sig, mspan)) in &self.ext_methods {
            if !mname.starts_with("convert_to_") || sig.params.is_empty() {
                continue;
            }
            if sig.params[0].1 == *from && sig.ret == *to {
                let _ = tkey;
                if seen_fn.insert(sig.ret.to_string() + &from_s + &to_s) {
                    out.push(Some(*mspan));
                }
            }
        }
        if !out.is_empty() {
            return out;
        }
        for (fname, sig) in &self.funcs {
            if let Some((tkey, mname)) = fname.rsplit_once('.') {
                if !mname.starts_with("convert_to_") || sig.params.is_empty() {
                    continue;
                }
                let _ = tkey;
                if sig.params[0].1 == *from && sig.ret == *to {
                    out.push(None);
                    break;
                }
            }
        }
        out
    }

    // --- patterns ---------------------------------------------------------

    fn bind_pattern(&mut self, pat: &Pattern, ty: &Type) {
        match pat {
            Pattern::Wildcard { .. } => {}
            Pattern::Binding { name, .. } => {
                self.define_at(&name.name, ty.clone(), name.span);
                // Record the binding in the flow-sensitive narrowing map so
                // lookups inside this scope (match-arm / if-let body) resolve
                // to the bound type even if an outer same-named binding exists
                // (match-arm binding narrowing).
                self.narrow(name.name.clone(), ty.clone());
                // Record the binding-site span type: destructured (and
                // match-arm) names otherwise leave no span entry, so
                // lowering resolves their method calls untyped and
                // multi-namespace methods misresolve (#417).
                let key = self.scope_key(name.span);
                self.span_types.insert(key, ty.clone());
                // Top-level destructured names are module globals (like
                // top-level `Decl`): record them for `tp.bindings` so
                // downstream passes (native globals collection) can type
                // them. Nested positions have env.len() > 1 (blocks push
                // scopes) and are excluded, mirroring `Stmt::Decl`.
                if self.env.len() == 1 {
                    self.new_bindings.insert(name.name.clone(), ty.clone());
                }
            }
            Pattern::Literal { value, span, .. } => {
                let lit_t = match value {
                    Lit::Int(_) => Type::Int,
                    Lit::Float(_) => Type::Float,
                    Lit::Str(_) => Type::Str,
                    Lit::Bool(_) => Type::Bool,
                };
                if let Err(e) = self.unifier.unify(&lit_t, ty) {
                    self.report_mismatch(e, *span);
                }
            }
            Pattern::Variant {
                name, arg, span, ..
            } => {
                self.bind_pattern_variant(name, arg, *span, ty);
            }
            Pattern::Or { pats, span, .. } => {
                if pats.is_empty() {
                    return;
                }
                // Snapshot current scope keys so we can diff what the
                // first alternative binds.
                let before: std::collections::HashSet<String> = self
                    .env
                    .last()
                    .map(|m| m.keys().cloned().collect())
                    .unwrap_or_default();
                self.bind_pattern(&pats[0], ty);
                let first_new: std::collections::HashMap<String, Type> = self
                    .env
                    .last()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|(k, _)| !before.contains(k))
                    .collect();
                let first_names: std::collections::HashSet<String> =
                    first_new.keys().cloned().collect();
                for alt in &pats[1..] {
                    // Bind alternative in a throwaway scope (no unused
                    // warnings) to collect its bindings for comparison.
                    self.env.push(std::collections::HashMap::new());
                    self.defined_names.push(std::collections::HashMap::new());
                    self.const_env.push(std::collections::HashMap::new());
                    self.bind_pattern(alt, ty);
                    let alt_map = self.env.pop().unwrap_or_default();
                    self.defined_names.pop();
                    self.const_env.pop();
                    let alt_names: std::collections::HashSet<String> =
                        alt_map.keys().cloned().collect();
                    if alt_names != first_names {
                        let mut diag = DiagKind::PatternArgumentError {
                            variant: "|".into(),
                            span: *span,
                            custom_message: Some(
                                "or-pattern alternatives must bind the same names".into(),
                            ),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                        continue;
                    }
                    for (name, alt_ty) in alt_map {
                        if let Some(first_ty) = first_new.get(&name) {
                            if let Err(e) = self.unifier.unify(&alt_ty, first_ty) {
                                self.report_mismatch(e, alt.span());
                            }
                        }
                    }
                }
            }
            Pattern::Tuple { pats, span, .. } => {
                let rt = self.unifier.resolve(ty);
                match rt {
                    Type::Tuple(inner_types) => {
                        if pats.len() != inner_types.len() {
                            let mut diag = DiagKind::PatternArgumentError {
                                variant: "tuple".into(),
                                span: *span,
                                custom_message: Some(format!(
                                    "expected tuple with {} elements, found {}",
                                    inner_types.len(),
                                    pats.len()
                                )),
                            }
                            .into_raw();
                            diag.span = Some(*span);
                            self.errors.push(diag);
                        } else {
                            for (pat, inner_ty) in pats.iter().zip(inner_types.iter()) {
                                self.bind_pattern(pat, inner_ty);
                            }
                        }
                    }
                    Type::Var(_) => {
                        // If type is unknown, bind all patterns to fresh vars
                        let fv = self.unifier.fresh_var_at(*span, "tuple element");
                        for pat in pats {
                            self.bind_pattern(pat, &fv);
                        }
                    }
                    other => {
                        let mut diag = DiagKind::PatternArgumentError {
                            variant: "tuple".into(),
                            span: *span,
                            custom_message: Some(format!(
                                "cannot destructure a value of type `{other}` into a tuple pattern"
                            )),
                        }
                        .into_raw();
                        diag.span = Some(*span);
                        self.errors.push(diag);
                    }
                }
            }
        }
    }

    /// Bind a `.Variant` pattern: constrains the scrutinee type for
    /// builtin variants (`.ok`/`.err` → `Result`, `.some`/`.none` → `Option`),
    /// then binds payload names to the resolved inner type.
    fn bind_pattern_variant(
        &mut self,
        name: &str,
        arg: &Option<Box<Pattern>>,
        span: Span,
        ty: &Type,
    ) {
        // Sherlock: a builtin pattern constrains an uninferred
        // scrutinee — `.ok`/`.err` proves `Result`, `.some`/`.none`
        // proves `Option`. A later arm from the other family then
        // reports a real mismatch instead of passing silently, and
        // payloads bind to known types instead of fresh vars.
        if let Type::Var(id) = self.unifier.resolve(ty) {
            let constrained = match name {
                "ok" | "err" => Some(Type::Result(
                    Box::new(self.unifier.fresh_var_at(span, ".ok/.err ok")),
                    Box::new(self.unifier.fresh_var_at(span, ".ok/.err err")),
                )),
                "some" | "none" => Some(Type::Option(Box::new(
                    self.unifier.fresh_var_at(span, ".some/.none"),
                ))),
                _ => None,
            };
            if let Some(ct) = constrained {
                self.unifier.bind(id, ct);
            }
        }
        let rt = self.unifier.resolve(ty);
        let inner = match (&rt, name) {
            (Type::Option(inner), "some") => self.bind_pattern_variant_option(inner, arg, span),
            (Type::Option(_), "none") => self.bind_pattern_variant_none(arg, span),
            (Type::Result(t, _), "ok") => match arg {
                Some(p) => Some((p.as_ref().clone(), (**t).clone())),
                None => {
                    let mut diag = DiagKind::PatternArgumentError {
                        variant: ".ok".into(),
                        span,
                        custom_message: Some("`.ok` pattern requires an argument".into()),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    diag = diag
                        .with_note(
                            "`.ok` always carries a value — write `.ok(v)` to use it or `.ok(_)` to ignore it",
                        )
                        .with_note("run `zz fix` to rewrite this automatically")
                        .with_fixit(FixIt::safe(
                            span,
                            ".ok(_)",
                            "add wildcard payload",
                        ));
                    self.errors.push(diag);
                    None
                }
            },
            (Type::Result(_, e), "err") => match arg {
                Some(p) => Some((p.as_ref().clone(), (**e).clone())),
                None => {
                    let mut diag = DiagKind::PatternArgumentError {
                        variant: ".err".into(),
                        span,
                        custom_message: Some("`.err` pattern requires an argument".into()),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    diag = diag
                        .with_note(
                            "`.err` always carries a value — write `.err(e)` to use it or `.err(_)` to ignore it",
                        )
                        .with_note("run `zz fix` to rewrite this automatically")
                        .with_fixit(FixIt::safe(
                            span,
                            ".err(_)",
                            "add wildcard payload",
                        ));
                    self.errors.push(diag);
                    None
                }
            },
            (Type::Enum(ename, eargs), vname) => {
                self.bind_pattern_variant_enum(ename, vname, eargs, arg, span)
            }
            (Type::Var(_), _) => arg.as_ref().map(|p| {
                (
                    p.as_ref().clone(),
                    self.unifier.fresh_var_at(span, "variant payload"),
                )
            }),
            (Type::Error, _) => {
                // Poisoned scrutinee: bind names as Error silently
                // so follow-on uses don't cascade (#246).
                if let Some(p) = arg {
                    self.bind_pattern(p, &Type::Error);
                }
                None
            }
            (other, vname) => {
                let mut diag = DiagKind::PatternDoesNotMatchScrutinee {
                    pattern: format!(".{vname}"),
                    ty: format!("{other}"),
                    span,
                    custom_message: Some(format!(
                        "pattern `.{vname}` does not match a value of type `{other}`"
                    )),
                }
                .into_raw();
                diag.span = Some(span);
                // Sherlock hints: point at the right variant family
                // for the scrutinee type (#247 follow-up).
                let hint: Option<String> = match (other, vname) {
                    (Type::Option(_), "ok") => {
                        Some("use `.some(x)` for the Option value".to_string())
                    }
                    (Type::Option(_), "err") => {
                        Some("Option has no `.err`; use `.some(x)` / `.none`".to_string())
                    }
                    (Type::Option(_), _) => {
                        Some("Option patterns are `.some(x)` / `.none`".to_string())
                    }
                    (Type::Result(_, _), "some") => {
                        Some("use `.ok(x)` for the Result value".to_string())
                    }
                    (Type::Result(_, _), "none") => Some(
                        "use `.err(e)` for the Result error; `.none` is an Option pattern"
                            .to_string(),
                    ),
                    (Type::Result(_, _), _) => {
                        Some("Result patterns are `.ok(x)` / `.err(e)`".to_string())
                    }
                    (Type::Bool, _) => Some("use `true` / `false` patterns for `bool`".to_string()),
                    _ => None,
                };
                if let Some(h) = hint {
                    diag = diag.with_note(h);
                }
                // Mismatch-first help when variant arms meet a plain
                // scalar scrutinee (user assumed Result/Option) (#247).
                if matches!(
                    other,
                    Type::Int | Type::Float | Type::Str | Type::Unit | Type::Bool
                ) {
                    diag = diag.with_note(format!(
                        "match on plain `{other}` needs no `.ok`/`.err` arms"
                    ));
                }
                self.errors.push(diag);
                // Bind the payload names as Error so their uses
                // don't cascade into `undefined variable` noise (#246).
                if let Some(p) = arg {
                    self.bind_pattern(p, &Type::Error);
                }
                None
            }
        };
        if let Some((p, inner)) = inner {
            self.bind_pattern(&p, &inner);
        }
    }

    /// Handle `.Variant` pattern on an enum scrutinee.
    fn bind_pattern_variant_enum(
        &mut self,
        ename: &str,
        vname: &str,
        eargs: &[Type],
        arg: &Option<Box<Pattern>>,
        span: Span,
    ) -> Option<(Pattern, Type)> {
        match self.enum_variant_payload(ename, vname, span) {
            Some(Some(pty)) => {
                // Mark variant as used for dead-variant detection.
                self.used_enum_variants
                    .insert((ename.to_string(), vname.to_string()));
                // Substitute the scrutinee's arguments for
                // the enum's parameters (`Box<int>` + `T`
                // → `int`), exactly like generic struct
                // field access.
                let inner = self.subst_enum_payload(ename, eargs, &pty);
                match arg {
                    Some(p) => Some((p.as_ref().clone(), inner)),
                    None => {
                        let mut diag = DiagKind::PatternArgumentError {
                            variant: format!(".{vname}"),
                            span,
                            custom_message: Some(format!(
                                "`.{vname}` pattern requires an argument (variant `{ename}.{vname}` holds a value)"
                            )),
                        }
                        .into_raw();
                        diag.span = Some(span);
                        self.errors.push(diag);
                        None
                    }
                }
            }
            Some(None) => {
                // Mark variant as used for dead-variant detection.
                self.used_enum_variants
                    .insert((ename.to_string(), vname.to_string()));
                if arg.is_some() {
                    let mut diag = DiagKind::PatternArgumentError {
                        variant: format!(".{vname}"),
                        span,
                        custom_message: Some(format!(
                            "`.{vname}` pattern takes no argument (variant `{ename}.{vname}` holds no value)"
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                }
                None
            }
            // Unknown variant: already reported; bind
            // nothing to suppress cascades.
            None => None,
        }
    }

    /// Handle `.some(x)` pattern: binds payload name to Option's inner type.
    fn bind_pattern_variant_option(
        &mut self,
        inner: &Type,
        arg: &Option<Box<Pattern>>,
        span: Span,
    ) -> Option<(Pattern, Type)> {
        match arg {
            Some(p) => Some((p.as_ref().clone(), (*inner).clone())),
            None => {
                let mut diag = DiagKind::PatternArgumentError {
                    variant: ".some".into(),
                    span,
                    custom_message: Some("`.some` pattern requires an argument".into()),
                }
                .into_raw();
                diag.span = Some(span);
                diag = diag
                    .with_note(
                        "`.some` always carries a value — write `.some(v)` to use it or `.some(_)` to ignore it",
                    )
                    .with_note("run `zz fix` to rewrite this automatically")
                    .with_fixit(FixIt::safe(
                        span,
                        ".some(_)",
                        "add wildcard payload",
                    ));
                self.errors.push(diag);
                None
            }
        }
    }

    /// Handle `.none` pattern: rejects any argument.
    fn bind_pattern_variant_none(
        &mut self,
        arg: &Option<Box<Pattern>>,
        span: Span,
    ) -> Option<(Pattern, Type)> {
        if arg.is_some() {
            // The fixit only applies to a wildcard payload:
            // dropping `.none(x)` would orphan uses of `x`
            // in the arm body, so named payloads get the
            // error + notes and the user edits by hand.
            let mut diag = DiagKind::PatternArgumentError {
                variant: ".none".into(),
                span,
                custom_message: Some("`.none` pattern takes no argument".into()),
            }
            .into_raw();
            diag.span = Some(span);
            diag = diag.with_note("`.none` carries no value — write `.none`");
            if matches!(arg.as_deref(), Some(Pattern::Wildcard { .. })) {
                diag = diag
                    .with_note("run `zz fix` to rewrite this automatically")
                    .with_fixit(FixIt::safe(span, ".none", "drop payload"));
            }
            self.errors.push(diag);
        }
        None
    }

    fn check_exhaustive(&mut self, st: &Type, arms: &[zz_span_ast::ast::MatchArm], span: Span) {
        // Poisoned scrutinee: the root error is already reported; skip
        // exhaustiveness noise (#246).
        if matches!(self.unifier.resolve(st), Type::Error) {
            return;
        }
        let enum_variants: Vec<(String, Option<Type>)> = match st {
            Type::Enum(ename, _) => self
                .enums
                .get(ename)
                .map(|s| s.variants.clone())
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        let analysis = exhaustive::analyze_match(arms, st, &enum_variants);

        // Guards never count as coverage: if the match is exhaustive only
        // when guarded arms are counted, say so on every missing witness.
        // The second analysis pass is only needed when there actually are
        // missing witnesses to annotate.
        let guard_note = if !analysis.exhaustive && !analysis.missing.is_empty() {
            let arms_counting_guards: Vec<zz_span_ast::ast::MatchArm> = arms
                .iter()
                .map(|a| {
                    let mut a = a.clone();
                    a.guard = None;
                    a
                })
                .collect();
            let counting_guards =
                exhaustive::analyze_match(&arms_counting_guards, st, &enum_variants);
            counting_guards.exhaustive
        } else {
            false
        };

        // Non-exhaustive: report each missing constructor as a named witness.
        for w in analysis.missing.iter() {
            let snippet = exhaustive::pat_snippet(w);
            let mut diag = DiagKind::NonExhaustiveMatch {
                scrutinee_ty: format!("{st}"),
                span,
                custom_message: Some(format!(
                    "non-exhaustive match: pattern `{snippet}` not covered"
                )),
            }
            .into_raw();
            diag.span = Some(span);
            diag = diag.with_note(format!("add arm(s) for {snippet} or a `_` wildcard arm"));
            if guard_note {
                diag = diag.with_note(format!(
                    "the arm covering `{snippet}` is guarded, so it does not count toward exhaustiveness"
                ));
            }
            if analysis.missing.len() == 1 {
                diag = diag.with_fixit(FixIt::safe(
                    span,
                    format!("{snippet} => () {{}}"),
                    "add missing arm",
                ));
            }
            self.errors.push(diag);
        }

        // Redundant arms: each unreachable arm reported exactly once.
        // Respect the Match lint level: Allow suppresses, Deny upgrades to Error.
        for &i in &analysis.redundant {
            if !self.levels.is_enabled(LintGroup::Match) {
                self.note_lint_suppressed(LintGroup::Match);
                continue;
            }
            let mut diag = DiagKind::RedundantArm {
                span: arms[i].pat.span(),
                custom_message: Some(
                    "unreachable match arm: already covered by an earlier arm".into(),
                ),
            }
            .into_raw();
            diag.span = Some(arms[i].pat.span());
            if self.levels.level_for(LintGroup::Match) == LintLevel::Deny {
                diag = diag.with_severity(Severity::Error);
            }
            self.errors.push(diag);
        }
    }

    fn negate_type(original: &Type, narrowed: &Type) -> Type {
        match original {
            Type::Union(members) => {
                let remaining: Vec<Type> =
                    members.iter().filter(|m| *m != narrowed).cloned().collect();
                match remaining.len() {
                    0 => Type::Never,
                    1 => remaining.into_iter().next().unwrap(),
                    _ => Type::Union(remaining),
                }
            }
            _ => original.clone(),
        }
    }

    /// Check an enum construction `Enum.Variant(args)` where `enum_name`
    /// is the already-canonicalized enum and `variant` the trailing call
    /// path component. Returns the enum type on success.
    fn check_enum_construction(
        &mut self,
        enum_name: &str,
        variant: &str,
        args: &[zz_span_ast::ast::Expr],
        named: &[(zz_span_ast::ast::Ident, zz_span_ast::ast::Expr)],
        span: Span,
    ) -> Option<Type> {
        let sig = self.enums.get(enum_name).cloned()?;
        let Some((_, payload)) = sig.variants.iter().find(|(v, _)| v == variant) else {
            let known: Vec<&str> = sig.variants.iter().map(|(v, _)| v.as_str()).collect();
            let mut diag = DiagKind::UnknownVariant {
                variant: variant.to_string(),
                on_enum: enum_name.to_string(),
                span,
                custom_message: Some(format!(
                    "unknown variant `{variant}` for enum `{enum_name}` (expected one of: {})",
                    known.join(", ")
                )),
            }
            .into_raw();
            diag.span = Some(span);
            self.errors.push(diag);
            return Some(Type::Enum(
                enum_name.to_string(),
                sig.generics
                    .iter()
                    .map(|_| self.unifier.fresh_var_at(span, "generic enum param"))
                    .collect(),
            ));
        };
        // Generic parameters instantiate to fresh variables, filled in
        // by unifying the payload below (struct-literal rule).
        let (gen_vars, gen_map) = self.fresh_enum_vars(enum_name);
        match payload {
            Some(pty) => {
                if !named.is_empty() {
                    let mut diag = DiagKind::EnumInitError {
                        name: format!("{enum_name}.{variant}"),
                        span,
                        custom_message: Some(format!(
                            "variant `{enum_name}.{variant}` takes positional arguments, not named arguments"
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                }
                // Tuple payloads `(T1, T2, ...)` accept one argument per

                // tuple element; single payloads accept exactly one.
                if let Type::Tuple(elem_types) = &pty {
                    if args.len() != elem_types.len() {
                        let mut diag = DiagKind::EnumVariantArgumentCount {
                            variant: variant.to_string(),
                            expected: elem_types.len(),
                            found: args.len(),
                            span,
                            custom_message: Some(format!(
                                "variant `{enum_name}.{variant}` takes {} arguments but {} given",
                                elem_types.len(),
                                args.len()
                            )),
                        }
                        .into_raw();
                        diag.span = Some(span);
                        self.errors.push(diag);
                        for arg in args {
                            self.check_expr(arg);
                        }
                    } else {
                        for (i, arg) in args.iter().enumerate() {
                            let at = self.check_expr(arg);
                            let exp = zz_infer::subst(&elem_types[i], &gen_map);
                            if let Err(e) = self.unifier.unify(&at, &exp) {
                                self.report_mismatch(e, arg.span());
                            }
                        }
                    }
                } else if args.len() != 1 {
                    let mut diag = DiagKind::EnumVariantArgumentCount {
                        variant: variant.to_string(),
                        expected: 1,
                        found: args.len(),
                        span,
                        custom_message: Some(format!(
                            "variant `{enum_name}.{variant}` takes 1 argument but {} given",
                            args.len(),
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                    for arg in args {
                        self.check_expr(arg);
                    }
                } else {
                    let at = self.check_expr(&args[0]);
                    let exp = zz_infer::subst(pty, &gen_map);
                    if let Err(e) = self.unifier.unify(&at, &exp) {
                        self.report_mismatch(e, args[0].span());
                    }
                }
            }
            None => {
                if !args.is_empty() || !named.is_empty() {
                    let mut diag = DiagKind::EnumVariantArgumentCount {
                        variant: variant.to_string(),
                        expected: 0,
                        found: args.len() + named.len(),
                        span,
                        custom_message: Some(format!(
                            "variant `{enum_name}.{variant}` takes no arguments but {} given",
                            args.len() + named.len(),
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    self.errors.push(diag);
                }
            }
        }
        // A value construction counts as using the enum's name (marks
        // imports used when the path is qualified).
        if enum_name.contains('.') {
            self.used_names.insert(enum_name.to_string());
        }
        // Generic parameters that are still unbound inference variables
        // (e.g. `Box.E` with no payload, or `Box.V(x)` with `x` untyped)
        // are left as-is here and defaulted to `unit` later at span-types
        // finalization via `default_variant_vars`. This is conservative:
        // it mirrors `.none` → `Option<unit>`, and any use that actually
        // constrains the generic fails loudly at check time rather than
        // silently weakening the type. Do NOT error here — single-pass
        // checking cannot see later uses that would pin the generic (e.g.
        // `Box.V(x)` followed by `b.get_or(0)`).
        Some(Type::Enum(
            enum_name.to_string(),
            gen_vars
                .iter()
                .map(|v| self.unifier.resolve_deep(v))
                .collect(),
        ))
    }

    fn check_func_body(&mut self, stmt: &Stmt, sig: &FuncSig) {
        let (name, params, body, ret_ty, decorators) = match stmt {
            Stmt::Func {
                name,
                params,
                body,
                ret,
                decorators,
                ..
            } => (name, params, body, ret.as_ref(), decorators),
            _ => {
                let mut diag = DiagKind::NestedFunctionNotSupported {
                    span: stmt.span(),
                    custom_message: Some(
                        "internal: check_func_body called with a non-Func statement".into(),
                    ),
                }
                .into_raw();
                diag.span = Some(stmt.span());
                self.errors.push(diag);
                return;
            }
        };
        // Phase 1: reset inference context for this body so var state does
        // not leak across function boundaries.
        self.infer_ctxt.vars.clear();
        self.infer_ctxt.obligations.clear();
        self.infer_ctxt.snapshot_stack.clear();
        self.push_scope();
        for (i, (pname, pty)) in sig.params.iter().enumerate() {
            // Bind with the source span when available (powers precise
            // diagnostics, e.g. the module-namespace shadow lint); the
            // signature table itself carries no spans.
            match params.get(i) {
                Some(p) => {
                    // The `self` receiver of an impl method may legitimately
                    // go unread (e.g. a constant method); don't flag it as an
                    // unused variable. Named-function parameters keep the
                    // warning.
                    let warn_unused = p.name.name != "self";
                    self.define_binding_at(&p.name.name, pty.clone(), p.name.span, warn_unused);
                }
                None => self.define(pname, pty.clone()),
            }
        }
        let prev_ret = self.current_ret.replace(sig.ret.clone());
        let prev_ret_span = std::mem::replace(&mut self.current_ret_span, ret_ty.map(|t| t.span));
        let prev_gen = std::mem::replace(&mut self.current_generics, sig.generics.clone());
        let prev_bounds = std::mem::replace(
            &mut self.current_bounds,
            sig.bounds.iter().cloned().collect(),
        );
        // Apply `@lint` decorator levels around body checking so one
        // declaration's allow/deny never leaks into the next.
        let mut lint_allow_groups: Vec<(LintGroup, Span)> = Vec::new();
        let prev_lint_state = if decorators.iter().any(|d| d.path == ["lint"]) {
            let prev = (self.levels.clone(), self.suppressed_lints.clone());
            let mut seen_keys: Vec<String> = Vec::new();
            for d in decorators {
                if d.path != ["lint"] {
                    continue;
                }
                if !d.args.is_empty() {
                    let diag = error_at("@lint does not accept positional arguments", d.span);
                    self.errors.push(diag);
                    continue;
                }
                for (key, value) in &d.named {
                    let action = key.name.as_str();
                    let level = match action {
                        "allow" => LintLevel::Allow,
                        "deny" => LintLevel::Deny,
                        other => {
                            let diag = error_at(format!("unknown lint action '{other}'"), d.span)
                                .with_code(ErrorCode(80));
                            self.errors.push(diag);
                            continue;
                        }
                    };
                    if seen_keys.contains(&action.to_string()) {
                        let diag = error_at(format!("duplicate lint key '{action}'"), d.span)
                            .with_code(ErrorCode(82));
                        self.errors.push(diag);
                        continue;
                    }
                    seen_keys.push(action.to_string());
                    let target = match value {
                        Expr::Ident { name, .. } => name.as_str(),
                        Expr::Str { value, .. } => value.as_str(),
                        _ => {
                            // Best-effort render of a non-identifier/string target
                            // so the unified message still names the value.
                            let rendered = match value {
                                Expr::Int { value, .. } => value.to_string(),
                                Expr::Float { value, .. } => value.to_string(),
                                Expr::Bool { value, .. } => value.to_string(),
                                _ => "<expression>".to_string(),
                            };
                            let diag = error_at(
                                format!("invalid lint target '{rendered}' for action '{action}'"),
                                d.span,
                            )
                            .with_code(ErrorCode(81));
                            self.errors.push(diag);
                            continue;
                        }
                    };
                    let group = match target {
                        "unused" => LintGroup::Unused,
                        "match" => LintGroup::Match,
                        "naming" => LintGroup::Naming,
                        "style" => LintGroup::Style,
                        other => {
                            let diag = error_at(
                                format!("invalid lint target '{other}' for action '{action}'"),
                                d.span,
                            )
                            .with_code(ErrorCode(81));
                            self.errors.push(diag);
                            continue;
                        }
                    };
                    if level == LintLevel::Allow {
                        lint_allow_groups.push((group, d.span));
                    }
                    self.levels.set(group, level);
                }
            }
            Some(prev)
        } else {
            None
        };

        let body_t = self.check_named_fn_body(body);
        self.current_ret = prev_ret;
        self.current_ret_span = prev_ret_span;
        self.current_generics = prev_gen;
        self.current_bounds = prev_bounds;
        self.pop_scope();
        // Dead-mutation lint (#278): value-typed params mutated without
        // ever being observed. Runs on the AST after the body checks so
        // it sees the final program even when type errors exist.
        zz_lints::value_lint::lint_dead_param_mutation(
            &sig.params,
            body,
            &mut self.errors,
            &self.levels,
        );
        // Restore levels only after body-scoped lints (`pop_scope`'s unused
        // warnings and dead-param mutation) have seen the `@lint` overrides.
        if let Some((prev_levels, prev_suppressed)) = prev_lint_state {
            if self.config.warn_dead_suppression {
                for (group, span) in &lint_allow_groups {
                    let before = prev_suppressed.get(group).copied().unwrap_or(0);
                    let after = self.suppressed_lints.get(group).copied().unwrap_or(0);
                    if prev_levels.is_enabled(*group) && after == before {
                        let group_name = lint_group_name(*group);
                        let func_name = name.join(".");
                        let diag = warning_at(
                            format!(
                                "@lint(allow = '{group_name}') on '{func_name}' suppresses nothing"
                            ),
                            *span,
                        )
                        .with_code(ErrorCode(83));
                        self.errors.push(diag);
                    }
                }
            }
            self.levels = prev_levels;
            self.suppressed_lints = prev_suppressed;
        }
        // D4 R1: check-then-act on state variables within this function body.
        crate::check_stmt::check_r1_in_block(self, body);
        let z19 = crate::check_stmt::check_z0019_in_block(self, body);
        self.errors.extend(z19);
        let _ = name;
        // A named function yields a value only through `return`, so its
        // fall-through type is `unit` unless every path diverges (`Never`,
        // e.g. ending in `if c { return 1 } else { return 2 }`). The body's
        // tail expression type is irrelevant here: it was discarded.
        //
        // A non-unit signature plus a fall-through is the missing-`return`
        // error — with an insertion fixit so `zz fix` can migrate the
        // corpus. An unresolved return (no annotation) is not "non-unit":
        // unifying it with `unit` is how the signature becomes `unit`.
        let resolved_body = self.unifier.resolve(&body_t);
        if matches!(resolved_body, Type::Error) {
            // The body already reported a type error: don't cascade a
            // return-type complaint on top of it.
            let _ = self.unifier.unify(&body_t, &sig.ret);
            return;
        }
        let resolved_ret = self.unifier.resolve(&sig.ret);
        // Implicit return type (no `->` annotation): warn when the body's
        // tail expression has a non-unit type, since it is silently
        // discarded and the function effectively returns `unit`.
        // Skip if any declaration in the body had a parse/lex error
        // (poisoned declaration) — that declaration is already broken.
        let body_has_poisoned = body.stmts.iter().any(|s| {
            if let Stmt::Decl { name, .. } = s {
                self.poisoned_decls.contains(&name.name)
            } else {
                false
            }
        });
        if !body_has_poisoned
            && matches!(resolved_ret, Type::Var(_))
            && !matches!(
                resolved_body,
                Type::Unit | Type::Void | Type::Never | Type::Error
            )
        {
            let last = body.stmts.last();
            let span = last.map(|s| s.span()).unwrap_or(body.span);
            let body_ty = self.unifier.resolve(&body_t);
            let mut diag = DiagKind::DiscardedNonUnitFunctionTail {
                span,
                custom_message: Some(format!(
                    "function has no `->` return type but its body yields `{body_ty}`; the last expression is discarded"
                )),
            }
            .into_raw();
            diag.span = Some(span);
            diag = diag.with_severity(Severity::Warning)
                .with_note(
                    "add an explicit `->` return type, or end the body with `return` / `()` to silence this warning",
                );
            self.errors.push(diag);
        }
        let ret_takes_value = !matches!(
            resolved_ret,
            Type::Unit | Type::Void | Type::Error | Type::Var(_)
        );
        // Phase 0 item 0.3: fall-through from reachability, not tail type.
        // `check_block` already tracks whether every path diverges
        // (`last_block_diverges`); use that instead of inspecting the tail
        // expression type, which can be `Unit` even after a `return`.
        let diverges = self.last_block_diverges;
        if ret_takes_value && !diverges {
            self.report_missing_return(body, &resolved_ret);
            return;
        }
        let fallthrough = if diverges { Type::Never } else { Type::Unit };
        if let Err(e) = self.unifier.unify(&fallthrough, &sig.ret) {
            self.report_mismatch(e, body.span);
        }
        // Phase 1: default unresolved integer literals to `int`.
        for vd in &self.infer_ctxt.vars {
            if vd.origin.reason == "integer literal" {
                if let Type::Var(id) = &vd.value {
                    if let Some(default) = &vd.default {
                        self.unifier.bind_if_unresolved(*id, default.clone());
                    }
                }
            }
        }
        definite_assignment::analyze_function_body(self, body);
    }

    /// Report a missing-return diagnostic with improved diagnostics:
    /// - unit-tail functions (println, match, etc.) get the message only, no fixit.
    /// - annotated non-unit functions that can fall through get error + fixit.
    /// - fixit is withheld for `if` without `else`, match arms, and `let`
    ///   bindings whose name is used later (intentional shadowings).
    fn report_missing_return(&mut self, body: &Block, ret_ty: &Type) {
        let last = body.stmts.last();
        let span = last.map(|s| s.span()).unwrap_or(body.span);
        // --- improved unit-tail detection using self.last_block_tail ---
        let unit_tail = match &self.last_block_tail {
            Some((_, ty)) => matches!(self.unifier.resolve(ty), Type::Unit | Type::Void),
            None => false,
        };
        // --- value-tail fixit position ---
        // withhold fixit for: if without else, match arms, let bindings
        // whose name is used later (intentional shadowings).
        let withhold_fixit = unit_tail
            || match last {
                Some(Stmt::Expr(Expr::If { els: None, .. })) => true,
                Some(Stmt::Expr(Expr::Match { .. })) => true,
                Some(Stmt::Decl { .. }) => {
                    let outer_names = body
                        .stmts
                        .iter()
                        .take(body.stmts.len() - 1)
                        .flat_map(Self::extract_names)
                        .collect::<std::collections::HashSet<_>>();
                    let let_name = Self::extract_name(last.unwrap());
                    outer_names.contains(&let_name.unwrap_or_default())
                }
                _ => false,
            };
        let value_tail = if withhold_fixit {
            None
        } else {
            let s = last.map(|stmt| stmt.span()).unwrap_or(body.span).start;
            Some(Span::new(s, s))
        };
        let mut diag = DiagKind::MissingReturn {
            ret_ty: format!("{ret_ty}"),
            span,
            custom_message: Some(format!(
                "function returns `{ret_ty}` but its body can fall through; add `return `"
            )),
        }
        .into_raw();
        diag.span = Some(span);
        diag = diag.with_note("named functions return a value only through `return`; the last expression is discarded");
        if let Some(insert_at) = value_tail {
            diag = diag.with_fixit(FixIt::safe(insert_at, "return ", "add `return`"));
        }
        self.errors.push(diag);
    }

    /// Extract an identifier name from a statement or expression for shadow-checking.
    fn extract_name(stmt: &Stmt) -> Option<String> {
        match stmt {
            Stmt::Decl { name, .. } => Some(name.name.clone()),
            Stmt::Expr(Expr::If { then, .. }) => Self::extract_name_from_block(then),
            Stmt::Expr(Expr::Match { .. }) => None,
            Stmt::Return {
                value: Some(Expr::Ident { name, .. }),
                ..
            } => Some(name.clone()),
            _ => None,
        }
    }

    fn extract_name_from_block(block: &Block) -> Option<String> {
        block.stmts.last().and_then(Self::extract_name)
    }

    /// Extract all identifier names from a statement (for shadow checking).
    fn extract_names(stmt: &Stmt) -> Vec<String> {
        match stmt {
            Stmt::Decl { name, .. } => vec![name.name.clone()],
            Stmt::Expr(Expr::If { then, .. }) => Self::extract_names_from_block(then),
            Stmt::For { body, .. } => Self::extract_names_from_block(body),
            Stmt::Return {
                value: Some(Expr::Ident { name, .. }),
                ..
            } => vec![name.clone()],
            _ => vec![],
        }
    }

    fn extract_names_from_block(block: &Block) -> Vec<String> {
        block.stmts.iter().flat_map(Self::extract_names).collect()
    }

    fn block_has_return(block: &Block) -> bool {
        block.stmts.iter().any(Self::stmt_has_return)
    }

    fn stmt_has_return(stmt: &Stmt) -> bool {
        match stmt {
            Stmt::Return { .. } => true,
            Stmt::For { body, .. } => Self::block_has_return(body),
            Stmt::Expr(Expr::While { body, .. }) => Self::block_has_return(body),
            Stmt::Expr(Expr::If { then, els, .. }) => {
                Self::block_has_return(then)
                    || els.as_ref().is_some_and(|e| Self::expr_has_return(e))
            }
            _ => false,
        }
    }

    fn expr_has_return(expr: &Expr) -> bool {
        match expr {
            Expr::Block(b) => Self::block_has_return(b),
            Expr::If { then, els, .. } => {
                Self::block_has_return(then)
                    || els.as_ref().is_some_and(|e| Self::expr_has_return(e))
            }
            _ => false,
        }
    }
}

/// Type-check an array literal, optionally propagating an expected element
/// type to each element (expectation propagation).
pub(crate) fn check_expr_array(
    checker: &mut Checker,
    elems: &[Expr],
    span: Span,
    elem_expectation: Option<&Type>,
) -> Type {
    let mut elem_types = Vec::new();
    for elem in elems {
        let et = match elem_expectation {
            Some(elem_ty) => {
                checker.check_expr_expect(elem, &Expectation::HasType(elem_ty.clone()), None)
            }
            None => checker.check_expr(elem),
        };
        elem_types.push(et);
    }
    // Unify all element types
    let merged = if elem_types.is_empty() {
        // An empty array literal has no elements to infer from, so its
        // element type stays an inference variable that later usage (e.g.
        // `n := []; n = n + 1`) can pin down — see the Z0071 deferred hint
        // in check_program_impl / check_stmt. Do NOT collapse to `Unit`,
        // which would make the type concrete and kill the inference hint.
        checker.unifier.fresh_var_at(span, "empty array element")
    } else {
        checker.merge_types(elem_types)
    };
    Type::Array(Box::new(merged))
}

/// Canonical lowercase name for a lint group, matching CLI `--allow`/`--deny`
/// spellings and the `@lint(allow = <group>)` target syntax.
fn lint_group_name(group: LintGroup) -> &'static str {
    match group {
        LintGroup::Unused => "unused",
        LintGroup::Match => "match",
        LintGroup::Naming => "naming",
        LintGroup::Style => "style",
    }
}
