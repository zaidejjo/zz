//! Expression lowering: literals, binary ops, function calls, field access,
//! collections, variants, closures, and match expressions.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use zz_codegen_ffi::ffi_impl;
use zz_frontend::ast::{
    BinOp, Block, Decorator, Expr, FmtPart, Ident, MatchArm, Param, Pattern, Stmt, UnOp,
};

use super::green::GreenCtx;
use super::*;

// Intern table for method-namespace strings. Replaces Box::leak so that
// each distinct tag leaks at most once per process.
static INTERNED_NAMES: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();

/// Intern a string, leaking it at most once per process. Returns a
/// `&'static str` that lives for the process lifetime.
pub(crate) fn intern_tag(tag: &str) -> &'static str {
    let map = INTERNED_NAMES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map.lock().unwrap();
    if let Some(s) = map.get(tag) {
        return s;
    }
    let leaked: &'static str = Box::leak(tag.to_string().into_boxed_str());
    map.insert(leaked.to_string(), leaked);
    leaked
}

// ── Route-handler request-use analysis ───────────────────────────────────
// True when a 1-param closure never references its parameter, letting the
// socket fast path skip request-dict construction. Deliberately
// over-approximate: ANY same-name Ident counts as a use (shadowing
// ignored), non-literal handlers never qualify. Misses only lose the
// optimization; a wrong `true` would miscompile, so every AST node type
// is matched explicitly — no wildcards (new variants fail loudly here).
fn closure_ignores_param(params: &[Param], body: &Expr) -> bool {
    let [p] = params else { return false };
    !mentions_ident(body, &p.name.name)
}

/// True when a call argument of type `Int` should be coerced to `Float` at the
/// monomorphized call site. Returns true when:
/// 1. `param_ty` is concrete `Type::Float` (e.g. `root(x: float, ...)`).
/// 2. `param_ty` is `Named(T)` generic AND `ret_ty` is concrete `Type::Float`
///    (e.g. `root(x: T, n: T) -> float` whose body does float C math — passing
///    `Int` args would otherwise monomorphize to `int64_t` params doing float
///    arithmetic on integer bits, causing garbage/infinite loops).
fn is_floatish_param(param_ty: Option<&zz_checker::Type>, ret_ty: &zz_checker::Type) -> bool {
    match param_ty {
        Some(zz_checker::Type::Float) => true,
        Some(zz_checker::Type::Named(_)) => matches!(ret_ty, zz_checker::Type::Float),
        _ => false,
    }
}

/// True when `cname` names a stdlib function whose scalar variants (`_u` /
/// `_T_`) are not emitted in user programs and would be undefined symbols at
/// link time (they resolve from `libzz_stdlib.a` instead). Used to skip
/// specialized lowering of stdlib calls in user code.
pub(crate) fn is_stdlib_cname(cname: &str) -> bool {
    // Match any dotted segment against the stdlib module list so both
    // qualified (`std.math.round`, `math.round`) and bare (`round`,
    // `sum`) spellings are recognized. Stdlib `_u` scalar variants are
    // not defined in user programs — they resolve from libzz_stdlib.a —
    // so specialized lowering of these would emit undefined symbols.
    const STDLIB_MODULES: &[&str] = &[
        "math", "str", "path", "vec", "json", "regexp", "time", "args", "colors", "http", "map",
        "set", "dec", "bytes", "csv", "testing", "cell", "env", "fs", "encoding", "net", "sqlz",
        "chan", "task", "option", "result", "dict", "test",
    ];
    let seg = cname.strip_prefix("std.").unwrap_or(cname);
    seg.split('.').any(|part| STDLIB_MODULES.contains(&part))
}

// ══════════════════════════════════════════════════════════════════════════════
// Constant expression folding (Phase 3)
// ══════════════════════════════════════════════════════════════════════════════

/// Resolve an expression to a compile-time constant, if it is one.
///
/// Accepts literal expressions (`Int`, `Float`, `Bool`, `Str`) and, for
/// constant propagation (3c), an `Ident`/`Path` whose binding is provably a
/// scalar constant in `NameCtx::const_vals`. Strings are not propagated
/// through variables (literal-only), so a non-literal `Str` operand returns
/// `None`.
pub(crate) fn const_of(expr: &Expr, names: &NameCtx) -> Option<ConstValue> {
    match expr {
        Expr::Int { value, .. } => Some(ConstValue::Int(*value)),
        Expr::Float { value, .. } => Some(ConstValue::Float(*value)),
        Expr::Bool { value, .. } => Some(ConstValue::Bool(*value)),
        Expr::Str { value, .. } => Some(ConstValue::Str(value.clone())),
        Expr::Ident { .. } | Expr::Path { .. } => {
            let joined = match expr {
                Expr::Ident { name, .. } => name.clone(),
                Expr::Path { parts, .. } => parts.join("."),
                _ => unreachable!(),
            };
            names
                .const_val(&joined)
                .map(|ConstVal { value }| value.clone())
        }
        Expr::Paren { expr, .. } => const_of(expr, names),
        // Recursively fold constant (sub)expressions so e.g. `2 + 3 * 4`
        // resolves to `Int(14)`: the inner `3 * 4` folds first, then the
        // outer `2 + 12`. Short-circuit ops (`&&`, `||`, `??`) on non-bool
        // operands are not folded (they're short-circuited at runtime).
        Expr::Binary {
            op, left, right, ..
        } => {
            let l = const_of(left, names)?;
            let r = const_of(right, names)?;
            fold_bin(*op, &l, &r)
        }
        Expr::Unary { op, expr, .. } => {
            let v = const_of(expr, names)?;
            fold_unary(*op, &v)
        }
        _ => None,
    }
}

/// Compute the compile-time result of `left op right`, matching the VM's
/// `eval_binary`/`eval_int_binary` semantics exactly.
///
/// Returns `None` when the operation would raise at runtime (int division by
/// zero, `i64::MIN / -1`, negative shift count, negative int exponent, string
/// non-concat ops, ...) so the caller keeps the runtime code path that raises
/// the error.
fn fold_bin(op: BinOp, l: &ConstValue, r: &ConstValue) -> Option<ConstValue> {
    use zz_frontend::ast::BinOp::*;

    match (l, r) {
        (ConstValue::Int(a), ConstValue::Int(b)) => match op {
            Add => Some(ConstValue::Int(a.wrapping_add(*b))),
            Sub => Some(ConstValue::Int(a.wrapping_sub(*b))),
            Mul => Some(ConstValue::Int(a.wrapping_mul(*b))),
            Div => {
                if *b == 0 || (*a == i64::MIN && *b == -1) {
                    None
                } else {
                    Some(ConstValue::Int(a.wrapping_div(*b)))
                }
            }
            Rem => {
                if *b == 0 || (*a == i64::MIN && *b == -1) {
                    None
                } else {
                    Some(ConstValue::Int(a.wrapping_rem(*b)))
                }
            }
            Pow => {
                if *b < 0 {
                    None
                } else {
                    Some(ConstValue::Int(a.wrapping_pow(*b as u32)))
                }
            }
            BitAnd => Some(ConstValue::Int(a & b)),
            BitOr => Some(ConstValue::Int(a | b)),
            BitXor => Some(ConstValue::Int(a ^ b)),
            Shl => {
                if *b < 0 {
                    None
                } else {
                    Some(ConstValue::Int(
                        ((*a as u64).wrapping_shl((*b as u64 & 63) as u32)) as i64,
                    ))
                }
            }
            Shr => {
                if *b < 0 {
                    None
                } else {
                    Some(ConstValue::Int(a.wrapping_shr((*b & 63) as u32)))
                }
            }
            Eq => Some(ConstValue::Bool(a == b)),
            Ne => Some(ConstValue::Bool(a != b)),
            Lt => Some(ConstValue::Bool(a < b)),
            Gt => Some(ConstValue::Bool(a > b)),
            Le => Some(ConstValue::Bool(a <= b)),
            Ge => Some(ConstValue::Bool(a >= b)),
            // `&&`/`||`/`??` are short-circuited at runtime, not via
            // eval_int_binary; don't fold them on ints.
            And | Or | Elvis => None,
        },
        (ConstValue::Float(a), ConstValue::Float(b)) => match op {
            Add => Some(ConstValue::Float(a + b)),
            Sub => Some(ConstValue::Float(a - b)),
            Mul => Some(ConstValue::Float(a * b)),
            Div => Some(ConstValue::Float(a / b)), // IEEE: div by zero → inf/nan, foldable
            Rem => Some(ConstValue::Float(a % b)),
            Pow => Some(ConstValue::Float(a.powf(*b))),
            Eq => Some(ConstValue::Bool(a == b)),
            Ne => Some(ConstValue::Bool(a != b)),
            Lt => Some(ConstValue::Bool(a < b)),
            Gt => Some(ConstValue::Bool(a > b)),
            Le => Some(ConstValue::Bool(a <= b)),
            Ge => Some(ConstValue::Bool(a >= b)),
            _ => None, // Bitwise/shift/logical not defined for floats
        },
        // Mixed int/float → promote to float (VM does this).
        (ConstValue::Int(a), ConstValue::Float(b)) => match op {
            Add => Some(ConstValue::Float(*a as f64 + b)),
            Sub => Some(ConstValue::Float(*a as f64 - b)),
            Mul => Some(ConstValue::Float(*a as f64 * b)),
            Div => Some(ConstValue::Float(*a as f64 / b)),
            Rem => Some(ConstValue::Float(*a as f64 % b)),
            Pow => Some(ConstValue::Float((*a as f64).powf(*b))),
            Lt => Some(ConstValue::Bool((*a as f64) < *b)),
            Gt => Some(ConstValue::Bool((*a as f64) > *b)),
            Le => Some(ConstValue::Bool((*a as f64) <= *b)),
            Ge => Some(ConstValue::Bool((*a as f64) >= *b)),
            Eq => Some(ConstValue::Bool((*a as f64) == *b)),
            Ne => Some(ConstValue::Bool((*a as f64) != *b)),
            _ => None,
        },
        (ConstValue::Float(a), ConstValue::Int(b)) => match op {
            Add => Some(ConstValue::Float(a + *b as f64)),
            Sub => Some(ConstValue::Float(a - *b as f64)),
            Mul => Some(ConstValue::Float(a * *b as f64)),
            Div => Some(ConstValue::Float(a / *b as f64)),
            Rem => Some(ConstValue::Float(a % *b as f64)),
            Pow => Some(ConstValue::Float(a.powf(*b as f64))),
            Lt => Some(ConstValue::Bool(*a < *b as f64)),
            Gt => Some(ConstValue::Bool(*a > *b as f64)),
            Le => Some(ConstValue::Bool(*a <= *b as f64)),
            Ge => Some(ConstValue::Bool(*a >= *b as f64)),
            Eq => Some(ConstValue::Bool(*a == *b as f64)),
            Ne => Some(ConstValue::Bool(*a != *b as f64)),
            _ => None,
        },
        (ConstValue::Str(a), ConstValue::Str(b)) => match op {
            Add => Some(ConstValue::Str(format!("{a}{b}"))),
            Eq => Some(ConstValue::Bool(a == b)),
            Ne => Some(ConstValue::Bool(a != b)),
            Lt => Some(ConstValue::Bool(a < b)),
            Gt => Some(ConstValue::Bool(a > b)),
            Le => Some(ConstValue::Bool(a <= b)),
            Ge => Some(ConstValue::Bool(a >= b)),
            _ => None, // string ops other than concat/comparison error at runtime
        },
        (ConstValue::Bool(a), ConstValue::Bool(b)) => match op {
            Eq => Some(ConstValue::Bool(a == b)),
            Ne => Some(ConstValue::Bool(a != b)),
            // VM `eval_binary` only supports `==`/`!=` on bools; ordering
            // (`<`/`>`/`<=`/`>=`) raises a runtime error, so do not fold it.
            Lt | Gt | Le | Ge => None,
            And => Some(ConstValue::Bool(*a && *b)),
            Or => Some(ConstValue::Bool(*a || *b)),
            _ => None,
        },
        // Any other type combination (str vs int/float/bool, etc.) → runtime error.
        _ => None,
    }
}

/// Compute the compile-time result of `op expr`, matching the VM's
/// `eval_unary` semantics exactly. Returns `None` on a type mismatch that
/// would raise at runtime.
fn fold_unary(op: UnOp, v: &ConstValue) -> Option<ConstValue> {
    use zz_frontend::ast::UnOp::*;

    match (op, v) {
        (Pos, v) => Some(v.clone()),
        (Neg, ConstValue::Int(i)) => Some(ConstValue::Int(i.wrapping_neg())),
        (Neg, ConstValue::Float(f)) => Some(ConstValue::Float(-f)),
        (Neg, _) => None,
        (Not, ConstValue::Bool(b)) => Some(ConstValue::Bool(!b)),
        (Not, _) => None,
        (BitNot, ConstValue::Int(i)) => Some(ConstValue::Int(!i)),
        (BitNot, _) => None,
    }
}

/// Fold a binary expression whose operands are compile-time constants into a
/// single emitted C expression. Returns `None` when not foldable (non-literal
/// operand or an op that would trap at runtime).
///
/// The returned C expression is the "boxed" form the caller expects
/// (`zz_int(...)`, `zz_float(...)`, `zz_bool(...)`, `zz_str_static(...)`),
/// so it can be spliced directly in place of `LoadConst; LoadConst; BinOp`.
fn fold_constant_expr(op: BinOp, left: &Expr, right: &Expr, names: &NameCtx) -> Option<String> {
    let l = const_of(left, names)?;
    let r = const_of(right, names)?;
    let res = fold_bin(op, &l, &r)?;
    Some(emit_const(&res))
}

/// Fold a unary expression whose operand is a compile-time constant into a
/// single emitted C expression. Returns `None` when not foldable.
fn fold_constant_unary(op: UnOp, expr: &Expr, names: &NameCtx) -> Option<String> {
    let v = const_of(expr, names)?;
    let res = fold_unary(op, &v)?;
    Some(emit_const(&res))
}

/// Emit a `ConstValue` as its boxed C expression form.
fn emit_const(v: &ConstValue) -> String {
    match v {
        ConstValue::Int(i) => format!("zz_int({i})"),
        ConstValue::Float(f) => {
            // Match VM float printing: `{:.1}` for integral values < 1e15,
            // else full `to_string()`. Mirrors `Expr::Float` lowering.
            // Non-finite values (NaN / ±Inf) have no standard C identifier,
            // so emit the same expressions the C runtime uses
            // (`math_const_c_literal` for `math.NAN` / `math.INF`) to keep
            // native builds compiling.
            if f.is_nan() {
                return "zz_float(0.0/0.0)".to_string();
            }
            if f.is_infinite() {
                return format!(
                    "zz_float({})",
                    if f.is_sign_positive() {
                        "1.0/0.0"
                    } else {
                        "-1.0/0.0"
                    }
                );
            }
            if *f == f.floor() && f.abs() < 1e15 {
                format!("zz_float({f:.1})")
            } else {
                format!("zz_float({f})")
            }
        }
        ConstValue::Bool(b) => format!("zz_bool({})", if *b { "true" } else { "false" }),
        ConstValue::Str(s) => format!("zz_str_static({})", c_escape_str(s)),
    }
}

/// C-escape a string for embedding in a `zz_str_static("...")` literal.
pub(crate) fn c_escape_str(s: &str) -> String {
    let mut o = String::from("\"");
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 32 => {
                o.push_str(&format!("\\x{:02x}", c as u32));
                if matches!(it.peek(), Some(n) if n.is_ascii_hexdigit()) {
                    o.push_str("\" \"");
                }
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

pub(crate) fn mentions_ident(e: &Expr, name: &str) -> bool {
    match e {
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => false,
        Expr::Ident { name: n, .. } => n == name,
        // Dotted chains: any segment match counts (over-approx, safe).
        Expr::Path { parts, .. } => parts.iter().any(|p| p == name),
        Expr::Fmt { parts, .. } => parts.iter().any(|pt| match pt {
            FmtPart::Text(_) => false,
            FmtPart::Expr(inner, _) => mentions_ident(inner, name),
        }),
        Expr::Paren { expr, .. } => mentions_ident(expr, name),
        Expr::Is { expr, .. } => mentions_ident(expr, name),
        Expr::Tuple { items, .. } => items.iter().any(|i| mentions_ident(i, name)),
        Expr::Unary { expr, .. } => mentions_ident(expr, name),
        Expr::Binary { left, right, .. } => {
            mentions_ident(left, name) || mentions_ident(right, name)
        }
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            mentions_ident(callee, name)
                || args.iter().any(|a| mentions_ident(a, name))
                || named.iter().any(|(_, v)| mentions_ident(v, name))
        }
        Expr::Closure { params, body, .. } => {
            params.iter().any(|p| mentions_default(&p.default, name)) || mentions_ident(body, name)
        }
        Expr::If {
            cond, then, els, ..
        } => {
            mentions_ident(cond, name)
                || mentions_block(then, name)
                || els.as_ref().is_some_and(|b| mentions_ident(b, name))
        }
        Expr::While { cond, body, .. } => mentions_ident(cond, name) || mentions_block(body, name),
        Expr::Match {
            scrutinee, arms, ..
        } => mentions_ident(scrutinee, name) || arms.iter().any(|a| mentions_match_arm(a, name)),
        Expr::IfLet {
            pat,
            value,
            then,
            els,
            ..
        } => {
            mentions_pat(pat, name)
                || mentions_ident(value, name)
                || mentions_block(then, name)
                || els.as_ref().is_some_and(|b| mentions_ident(b, name))
        }
        Expr::Try { expr, .. } => mentions_ident(expr, name),
        Expr::Block(b) => mentions_block(b, name),
        Expr::Variant { arg, .. } => arg.as_ref().is_some_and(|a| mentions_ident(a, name)),
        Expr::Array { elems, .. } => elems.iter().any(|el| mentions_ident(el, name)),
        Expr::Dict { entries, .. } => entries
            .iter()
            .any(|(k, v)| mentions_ident(k, name) || mentions_ident(v, name)),
        // Field name is a static member, never a variable use.
        Expr::Field { obj, .. } => mentions_ident(obj, name),
        Expr::Range { start, end, .. } => mentions_ident(start, name) || mentions_ident(end, name),
        Expr::StructInit { fields, .. } => fields.iter().any(|(_, v)| mentions_ident(v, name)),
        Expr::Index { obj, index, .. } => mentions_ident(obj, name) || mentions_ident(index, name),
        Expr::Slice {
            obj, start, end, ..
        } => {
            mentions_ident(obj, name)
                || start.as_ref().is_some_and(|s| mentions_ident(s, name))
                || end.as_ref().is_some_and(|e| mentions_ident(e, name))
        }
        Expr::ListComp {
            body, iter, filter, ..
        } => {
            mentions_ident(body, name)
                || mentions_ident(iter, name)
                || filter.as_ref().is_some_and(|f| mentions_ident(f, name))
        }
    }
}

fn mentions_default(default: &Option<Box<Expr>>, name: &str) -> bool {
    default.as_ref().is_some_and(|d| mentions_ident(d, name))
}

fn mentions_block(b: &Block, name: &str) -> bool {
    b.stmts.iter().any(|s| mentions_stmt(s, name))
}

fn mentions_match_arm(a: &MatchArm, name: &str) -> bool {
    mentions_pat(&a.pat, name)
        || a.guard.as_ref().is_some_and(|g| mentions_ident(g, name))
        || mentions_ident(&a.body, name)
}

// Pattern bindings declare names; references in guards/bodies are walked
// separately (counting a binding as a use would only ever miss the opt).
fn mentions_pat(p: &Pattern, _name: &str) -> bool {
    // Bindings declare names; a use in a guard/body is walked separately.
    // Always false here (over-approx would only ever miss the opt).
    match p {
        Pattern::Wildcard { .. } | Pattern::Binding { .. } | Pattern::Literal { .. } => false,
        Pattern::Variant { arg, .. } => arg.as_ref().is_some_and(|a| mentions_pat(a, _name)),
        Pattern::Tuple { pats, .. } | Pattern::Or { pats, .. } => {
            pats.iter().any(|q| mentions_pat(q, _name))
        }
    }
}

fn mentions_stmt(s: &Stmt, name: &str) -> bool {
    match s {
        Stmt::Decl { value, .. } => mentions_ident(value, name),
        Stmt::Trait { .. } => false,
        Stmt::Import { .. } | Stmt::Break { .. } | Stmt::Continue { .. } | Stmt::Link { .. } => {
            false
        }
        Stmt::Func {
            params,
            body,
            decorators,
            ..
        } => {
            params.iter().any(|p| mentions_default(&p.default, name))
                || mentions_block(body, name)
                || decorators.iter().any(|d| mentions_decorator(d, name))
        }
        Stmt::Return { value, .. } => value.as_ref().is_some_and(|v| mentions_ident(v, name)),
        // Struct shapes, aliases, and enums carry types only (enum
        // payloads are types, but mentioning a type never forces a
        // value into a closure — same rule as struct fields).
        Stmt::Struct { .. } | Stmt::TypeAlias { .. } | Stmt::Enum { .. } => false,
        Stmt::Impl { methods, .. } => methods.iter().any(|m| mentions_stmt(m, name)),
        Stmt::For { iter, body, .. } => mentions_ident(iter, name) || mentions_block(body, name),
        Stmt::Defer { expr, .. } => mentions_ident(expr, name),
        Stmt::Atomic { body, .. } => mentions_block(body, name),
        Stmt::Assign { target, value, .. } => {
            mentions_ident(target, name) || mentions_ident(value, name)
        }
        Stmt::CompoundAssign { target, value, .. } => {
            mentions_ident(target, name) || mentions_ident(value, name)
        }
        Stmt::Destructure { pat, value, .. } => {
            mentions_pat(pat, name) || mentions_ident(value, name)
        }
        Stmt::ExternBlock { items, .. } => items
            .iter()
            .any(|f| f.params.iter().any(|p| mentions_default(&p.default, name))),
        Stmt::Expr(e) => mentions_ident(e, name),
    }
}

fn mentions_decorator(d: &Decorator, name: &str) -> bool {
    d.args.iter().any(|a| mentions_ident(a, name))
        || d.named.iter().any(|(_, v)| mentions_ident(v, name))
}

/// Temporarily sets [`Lowerer::native_call_args`] while lowering the
/// arguments of a native call, then resets it on drop (covers every
/// early-return path out of `emit_call`). Natives borrow their arguments,
/// so Ident arguments are passed bare instead of `zz_clone`d.
struct NativeCallArgsGuard<'a> {
    cell: &'a std::cell::Cell<bool>,
}
impl<'a> Drop for NativeCallArgsGuard<'a> {
    fn drop(&mut self) {
        self.cell.set(false);
    }
}

/// Temporarily sets [`Lowerer::adopt_arg`] while lowering arguments of a
/// `zz_vec_append` native call, then resets on drop. When set, f-string
/// builders passed as arguments skip freeze+clone+release — the array
/// adopts the mutable builder directly.
struct AdoptArgGuard<'a> {
    cell: &'a std::cell::Cell<bool>,
}
impl<'a> Drop for AdoptArgGuard<'a> {
    fn drop(&mut self) {
        self.cell.set(false);
    }
}

impl Lowerer {
    /// Emit a block in value position, returning a C expression string
    /// for its tail value. Shared by value-position blocks and if-branch
    /// bodies so both agree on what a branch yields. A trailing `if`
    /// tail recurses through value-position if lowering, so elif chains
    /// yield branch values instead of unit.
    /// Static C scalar type of a block's tail value, when the tail is a
    /// single expression. `None` means the block value is already boxed (or
    /// comes from a non-expression tail such as a trailing declaration).
    pub(crate) fn block_tail_scalar_type(
        &self,
        b: &Block,
        names: &NameCtx,
    ) -> Option<&'static str> {
        match b.stmts.last()? {
            Stmt::Expr(e) => crate::context::scalar_operand_type(e, names),
            _ => None,
        }
    }

    pub(crate) fn emit_block_value(
        &self,
        b: &Block,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        names.clear_array_lens();
        // Lexical scope: declarations inside the block (including
        // shadowing re-declarations) must not leak into the enclosing
        // NameCtx — the C declarations live inside braces, so a stale
        // entry would resolve to an out-of-scope identifier (or a shadowed
        // one). Mirrors the for-loop body's push/pop_scope discipline.
        names.push_scope();
        let tail_saved = names.stack.get("__tail").map(|v| v.len()).unwrap_or(0);
        let n = b.stmts.len();
        for (i, stmt) in b.stmts.iter().enumerate() {
            self.emit_stmt(stmt, names, out, i == n - 1);
        }
        let tail_tmp = names.stack.get_mut("__tail").and_then(|v| {
            if v.len() > tail_saved {
                v.pop().map(|(t, _)| t)
            } else {
                None
            }
        });
        let result = if let Some(tmp) = tail_tmp {
            tmp
        } else if let Some(Stmt::Expr(e)) = b.stmts.last() {
            if matches!(e, Expr::If { .. }) {
                self.emit_expr(e, names, out)
            } else {
                self.emit_tail_value(e, names, out)
            }
        } else if let Some(Stmt::Decl { name, .. }) = b.stmts.last() {
            // Trailing `:=`: the declared value is the block's value
            // (VM slot semantics). Return the local, boxed.
            let n = name.name.clone();
            self.decl_tail_value(&n, names, out)
                .unwrap_or_else(|| "zz_unit()".to_string())
        } else {
            "zz_unit()".to_string()
        };
        names.pop_scope();
        result
    }

    /// Return expression for a trailing-`Decl` tail: the declared local,
    /// boxed to a `zz_value` (scalars via constructors, refcounted via
    /// clone, unboxed structs via the object boxer). `None` when the
    /// local is unknown (caller falls back to unit).
    pub(crate) fn decl_tail_value(
        &self,
        name: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> Option<String> {
        let cid = names.lookup(name)?.to_string();
        let ctype = names.lookup_type(name).unwrap_or("zz_value").to_string();
        match ctype.as_str() {
            "int64_t" => Some(format!("zz_int({cid})")),
            "double" => Some(format!("zz_float({cid})")),
            "bool" => Some(format!("zz_bool({cid})")),
            t if t.starts_with("zz_struct_") => {
                let sname = match names.checker_types.get(name) {
                    Some(zz_checker::Type::Struct(s, _)) => s.clone(),
                    _ => return None,
                };
                let ident = Expr::Ident {
                    name: name.to_string(),
                    span: zz_frontend::span::Span::new(0, 0),
                    node_id: zz_frontend::ast::NodeId::default(),
                };
                Some(self.emit_boxed_value(&sname, &ident, names, out))
            }
            _ => Some(format!("zz_clone({cid})")),
        }
    }

    /// Compile `e`, wrapping each maximal pure region that reads `state` in
    /// one `zz_state_lock`/`zz_state_unlock` pair (R1/R2). A call's cell
    /// (receiver + arguments) is the region; the returned call expression is
    /// used by the caller only after the unlock statement in `out`, so the
    /// call itself runs outside the lock.
    pub(crate) fn emit_expr(&self, e: &Expr, names: &mut NameCtx, out: &mut String) -> String {
        if self.state_region_pure(e) {
            self.state_read_batch_depth.set(1);
            out.push_str("    zz_state_global_lock();\n");
            let v = self.emit_expr_inner(e, names, out);
            out.push_str("    zz_state_global_unlock();\n");
            self.state_read_batch_depth.set(0);
            return v;
        }
        self.emit_expr_inner(e, names, out)
    }

    fn emit_expr_inner(&self, e: &Expr, names: &mut NameCtx, out: &mut String) -> String {
        // Statement-direct flag: true when this expression is the
        // outermost value of a statement-level position (set by the
        // statement lowerer). Consumed here so only the direct child
        // observes it — nested expressions (tuple elements, call
        // arguments, block contents) always see false.
        let stmt_direct = self.stmt_direct.replace(false);
        // Consume the borrow hint here so only the expression it was set
        // for observes it; nested expressions always see `false`.
        let fmt_borrow = self.fmt_borrow.replace(false);
        match e {
            Expr::Int { value, .. } => format!("zz_int({value})"),
            Expr::Float { value, .. } => {
                let s = if *value == (*value).floor() && (*value).abs() < 1e15 {
                    format!("{value:.1}")
                } else {
                    format!("{value}")
                };
                format!("zz_float({s})")
            }
            Expr::Bool { value, .. } => {
                format!("zz_bool({})", if *value { "true" } else { "false" })
            }
            Expr::Str { value, span, .. } => self.emit_str_literal(value, *span, names, out),
            Expr::Fmt { parts, .. } => {
                // Full fstring: build with a pre-sized mutable string builder,
                // then freeze to an immutable ZZ_STR. Avoids the per-part
                // realloc+memcpy cascade of zz_binop_cat when the result
                // grows — the common case in loops (`s = fmt"..."` reassigned
                // each iteration). zz_str_freeze retags in place (the builder
                // is exclusively owned), so the result is a plain immutable
                // ZZ_STR that every consumer accepts.
                let fvar = names.fresh("__fmt");
                let mut est: usize = 0;
                for part in parts {
                    match part {
                        FmtPart::Text(t) => est += t.len(),
                        FmtPart::Expr(..) => est += 16,
                    }
                }
                est = est.max(16);
                let adopt = self.adopt_arg.get();
                // When the builder will be adopted by `zz_vec_append`, skip
                // the scope cleanup — the array takes ownership after the call.
                // Otherwise attach cleanup so it is released when it goes out
                // of scope (e.g. a standalone f-string passed directly to
                // `fs.write_chunk`/`println` with no binding).
                if adopt {
                    out.push_str(&format!("    zz_value {fvar} = zz_str_new_mut({est});\n"));
                } else {
                    out.push_str(&format!(
                        "    zz_value {fvar} __attribute__((cleanup(zz_release))) = zz_str_new_mut({est});\n"
                    ));
                }
                for part in parts {
                    match part {
                        FmtPart::Text(t) => {
                            if t.is_empty() {
                                continue;
                            }
                            // Append literal text directly into the builder,
                            // avoiding the per-part zz_value temp + zz_clone
                            // + zz_release that `zz_str_append_mut_str` needs.
                            let escaped = Self::c_escape(t);
                            out.push_str(&format!(
                                "    zz_str_append_mut_lit(&{fvar}, \"{escaped}\", {});\n",
                                t.len()
                            ));
                        }
                        FmtPart::Expr(inner, spec) => {
                            // Direct scalar formatting into the builder:
                            // avoids the per-part zz_to_str malloc +
                            // memcpy + release (the dominant cost in scalar-
                            // heavy f-strings like `{"item{i}"}` in loops).
                            // Only valid with no format spec and a pure
                            // scalar operand (`scalar_operand_c` guarantees
                            // side-effect-free C text).
                            if spec.is_none() {
                                if let (Some(t), Some(raw)) = (
                                    scalar_operand_type(inner, names),
                                    scalar_operand_c(inner, names),
                                ) {
                                    let helper = match t {
                                        "int64_t" => "zz_str_append_int",
                                        "double" => "zz_str_append_double",
                                        "bool" => "zz_str_append_bool",
                                        _ => "",
                                    };
                                    if !helper.is_empty() {
                                        out.push_str(&format!("    {helper}(&{fvar}, {raw});\n"));
                                        continue;
                                    }
                                }
                            }
                            let v = self.emit_expr(inner, names, out);
                            // Unboxed structs render through their generated
                            // `debug_string` (a raw C struct is not a
                            // `zz_value`). Format specs on structs keep the
                            // old path.
                            if spec.is_none() {
                                if let Some(sname) = self.unboxed_struct_of_expr(inner, names) {
                                    let s = self.stringify_struct_value(&sname, v, names, out);
                                    out.push_str(&format!(
                                        "    zz_str_append_mut_str(&{fvar}, {s}); zz_release(&{s});\n"
                                    ));
                                    continue;
                                }
                            }
                            let boxed_v = box_scalar_operand(inner, names, &v);
                            if let Some(ref s) = spec {
                                let spec_str = format!("\"{}\"", Self::c_escape(s));
                                out.push_str(&format!(
                                    "    {{ zz_value _r = zz_str_owned(zz_to_str_fmt({boxed_v}, {spec_str})); zz_str_append_mut_str(&{fvar}, _r); zz_release(&_r); }}\n"
                                ));
                            } else {
                                out.push_str(&format!(
                                    "    {{ zz_value _r = zz_to_str({boxed_v}, &(int){{0}}); zz_str_append_mut_str(&{fvar}, _r); zz_release(&_r); }}\n"
                                ));
                            }
                        }
                    }
                }
                // When adopted by `zz_vec_append`, keep the builder mutable
                // (ZZ_MUTABLE_STR) so the array can adopt it without cloning.
                // Otherwise freeze to immutable ZZ_STR for general consumers.
                if adopt {
                    // builder stays mutable; array adopts it directly
                } else {
                    out.push_str(&format!("    {fvar} = zz_str_freeze({fvar});\n"));
                }
                // The builder above owns one share via its scope cleanup.
                // Consumers that *take* ownership (return, let binding,
                // `zz_assign`, `zz_index_set`) must get their own retained
                // share, otherwise the cleanup frees the value while the
                // consumer still points at it (use-after-free / heap
                // corruption). Retaining consumers — native arguments,
                // container elements (`zz_vec_append`) and boxed struct
                // fields (`zz_object_set_field`) — instead want the bare
                // builder: they clone internally, so an extra retain would
                // leak. `fmt_borrow` marks those retaining positions.
                if adopt || fmt_borrow || self.native_call_args.get() {
                    fvar
                } else {
                    format!("zz_clone({fvar})")
                }
            }
            Expr::Ident { name, .. } => {
                // A local binding (parameter, loop var, block local) shadows
                // any module-level state binding of the same bare name.
                // Resolve locals first so e.g. `path.join(a: str, b: str)`
                // reads its parameters, not the program's state `a`/`b`.
                // Only names that are not locally bound fall through to the
                // state-read path below (which emits `zz_state_load_checked`
                // against `zz_state_<name>` globals that program units
                // declare `extern`; stdlib units must never reference them).
                match names.lookup(name) {
                    Some(cid) => {
                        // Check if the variable is a scalar type that can be used directly
                        if let Some(ctype) = names.lookup_type(name) {
                            // Moved-from temporaries (`x = f(x)` fast path):
                            // the slot was taken, so pass the temp through
                            // without a `zz_clone` bump.
                            if super::move_elide::is_moved_type(Some(ctype)) {
                                return cid.to_string();
                            }
                            match ctype {
                                "int64_t" | "double" => cid.to_string(),
                                "bool" => format!("zz_bool({cid})"),
                                // Raw C structs are Copy (not refcounted) — pass
                                // through; cloning would also be a type error
                                // (zz_clone takes zz_value).
                                t if t.starts_with("zz_struct_") => cid.to_string(),
                                t if t.starts_with("zz_enum_") => cid.to_string(),
                                _ => {
                                    // Native callees borrow their arguments
                                    // (they never retain/release them), so pass
                                    // the bare local instead of zz_clone — a
                                    // clone would bump the refcount with nothing
                                    // to drop it, leaking the share.
                                    if self.native_call_args.get() {
                                        cid.to_string()
                                    } else {
                                        format!("zz_clone({cid})")
                                    }
                                }
                            }
                        } else {
                            // Fallback to safe behavior if type unknown
                            format!("zz_clone({cid})")
                        }
                    }
                    None if self.state_set.contains(name) => {
                        // State variable read: read under the state lock when
                        // concurrency is reachable, else plain access (D8
                        // lock elision). `zz_state_load_checked` still guards
                        // read-before-init (D1). When inside a batched read
                        // (state_read_batch_depth > 0), emit_state_read skips
                        // lock/unlock since the outermost caller already holds it,
                        // so multiple state reads in one expression (e.g. `a + b`)
                        // are atomic under a single lock acquisition.
                        let cid = Lowerer::state_cid(name);
                        let flag = format!("{}_init", cid);
                        let tmp = names.fresh("_s");
                        self.emit_state_read(&cid, &flag, name, &tmp, out);
                        tmp
                    }
                    None => {
                        // Bare selective-import consts (`import std.math(PI)`
                        // then `PI`, or `PI as pi`) lower to float literals.
                        // Resolve through the import-alias map first (`pi` →
                        // `std.math.PI`), then consult the math-constant table.
                        if let Some(lit) = math_const_c_literal(name).or_else(|| {
                            self.import_fn_aliases
                                .get(name)
                                .and_then(|c| math_const_c_literal(c))
                        }) {
                            return lit;
                        }
                        // First-class reference to a named function
                        // (`f := join`): box the static function when it
                        // resolves (selective-import canonical first, then
                        // the bare spelling).
                        if let Some(fv) = self.static_func_value_ident(name) {
                            return fv;
                        }
                        // Anything else unknown: fall back to a clone of the
                        // name (checker should have rejected invalid names
                        // upstream).
                        format!("zz_clone({name})")
                    }
                }
            }

            Expr::Path { parts, span, .. } => {
                // State reads: lock, clone from zz_state_*, unlock.
                // After namespace rewriting, top-level state bindings are
                // dotted paths (e.g. `test_state_simple.x`). Match against
                // the full joined name since state_set holds dotted names.
                let joined = parts.join(".");
                if self.state_set.contains(&joined) {
                    let cid = Lowerer::state_cid(&joined);
                    let flag = format!("{}_init", cid);
                    let tmp = names.fresh("_s");
                    self.emit_state_read(&cid, &flag, &joined, &tmp, out);
                    return tmp;
                }
                // Field read on a `state` binding (`cfg.x`, `cfg.a.b`): the
                // slot is a boxed runtime object, so read it under the state
                // lock and chain the object accessors. The result stays
                // boxed (`zz_value`), like every other field-read path.
                if let Some((sname, fields)) = self.state_field_path(parts) {
                    let cid = Lowerer::state_cid(&sname);
                    let flag = format!("{}_init", cid);
                    let tmp = names.fresh("_s");
                    self.emit_state_read(&cid, &flag, &sname, &tmp, out);
                    let mut acc = format!("zz_object_get_field(&{tmp}, \"{}\")", fields[0]);
                    for field in &fields[1..] {
                        let obj = names.fresh("_sf");
                        out.push_str(&format!("    zz_value {obj} = {acc};\n"));
                        acc = format!("zz_object_get_field(&{obj}, \"{field}\")");
                    }
                    return acc;
                }
                // Unit-variant value (`Token.Eof`, no parens): precise via
                // the HIR type when available, else by enum name (keeps
                // typeless top-level scripts working). Both yield to
                // shadowing values, mirroring the checker.
                if parts.len() >= 2 {
                    // `ty_at` gives the canonical (possibly qualified) enum
                    // name, which matches the tp.enums key. `head` may be
                    // short (`Shape`) while `enum_name` is qualified
                    // (`vm_test.Shape`), so don't compare them.
                    if let Some(zz_checker::Type::Enum(enum_name, _)) =
                        self.ty_at(names, *span).cloned()
                    {
                        let variant = parts.last().cloned().unwrap_or_default();
                        if self.is_variable_enum(enum_name.as_str()) {
                            // Variable mode: flat tagged-union `{ tag, {} }`.
                            let tag = self.enum_tag_const(enum_name.as_str(), variant.as_str());
                            let ctype = self.enum_c_type(enum_name.as_str());
                            return format!("({ctype}) {{ .tag = {tag}, .payload = {{}} }}");
                        }
                        return format!("zz_object_new(\"{enum_name}.{variant}\", NULL, 0)");
                    }
                    // Name-table fallback for typeless positions. Search enum
                    // keys for a last-segment match on `head`.
                    let head = parts[..parts.len() - 1].join(".");
                    let head_last = head.split('.').next_back().unwrap_or(&head);
                    let variant = parts.last().cloned().unwrap_or_default();
                    let head_is_value = names.lookup(&head).is_some();
                    if !head_is_value {
                        if let Some(ename) = self
                            .tp
                            .enums
                            .keys()
                            .find(|k| k.split('.').next_back() == Some(head_last))
                        {
                            let sig = self.tp.enums.get(ename).unwrap();
                            // Unit variants only here: payload variants must
                            // use call form (checker-enforced).
                            let is_unit = sig
                                .variants
                                .iter()
                                .find(|(v, _)| v == &variant)
                                .is_some_and(|(_, p)| p.is_none());
                            if is_unit {
                                if sig.variable {
                                    let tag = self.enum_tag_const(ename.as_str(), variant.as_str());
                                    let ctype = self.enum_c_type(ename.as_str());
                                    return format!(
                                        "({ctype}) {{ .tag = {tag}, .payload = {{}} }}"
                                    );
                                }
                                return format!("zz_object_new(\"{ename}.{variant}\", NULL, 0)");
                            }
                        }
                    }
                }
                // Handle struct field access (e.g., p.x or r.origin.x)
                if parts.len() == 2 {
                    if let Some(base_name) = names.lookup(&parts[0]) {
                        if let Some(base_type) = names.lookup_type(&parts[0]) {
                            // Check if base is a struct type
                            if self.is_struct_type_str(base_type) {
                                let field_name = &parts[1];
                                // Wrap scalar fields in the correct boxing
                                // so the result is always a `zz_value`.
                                // The `auto_box` idempotency guard prevents
                                // double-boxing when callers also call auto_box.
                                if let Some(field_c_type) =
                                    self.field_type_from_struct(base_type, field_name)
                                {
                                    let raw = format!("({base_name}).{field_name}");
                                    match field_c_type {
                                        "int64_t" => return format!("zz_int({raw})"),
                                        "double" => return format!("zz_float({raw})"),
                                        "bool" => return format!("zz_bool({raw})"),
                                        // Non-scalar field (boxed): clone.
                                        _ => return format!("zz_clone({raw})"),
                                    }
                                }
                                // Promoted field through an embedded struct
                                // (`u.id` → `(u).Base.id`).
                                if let Some(root) = self.unmangled_struct_name(base_type) {
                                    if let Some((chain, leaf)) =
                                        self.resolve_access_chain(&root, &parts[1..])
                                    {
                                        let mut raw = format!("({base_name})");
                                        for p in &chain {
                                            raw = format!("({raw}).{p}");
                                        }
                                        return auto_box(&raw, Some(leaf.as_str()));
                                    }
                                }
                                // Unknown field on a struct: fall through to
                                // the generic lookup below (the checker
                                // rejects unknown fields, so this is
                                // unreachable for valid programs).
                            } else if base_type == "zz_value" {
                                // Boxed object field access: u.name where u is a boxed struct
                                // Use runtime function to get the field value.
                                let field_name = &parts[1];
                                return format!(
                                    "zz_object_get_field(&{base_name}, \"{field_name}\")"
                                );
                            }
                        }
                    }
                }

                // Handle nested struct field access (e.g., r.origin.x = parts[0..2] + parts[2])
                if parts.len() >= 3 {
                    // Try to find the base variable
                    if let Some(base_name) = names.lookup(&parts[0]).map(str::to_string) {
                        if let Some(base_type) = names.lookup_type(&parts[0]).map(str::to_string) {
                            if self.is_struct_type_str(&base_type) {
                                // General promotion-aware resolution first:
                                // covers direct chains of any depth plus
                                // embedded hops (e.g. `o.Mid.Inner.x`).
                                if let Some(root) = self.unmangled_struct_name(&base_type) {
                                    if let Some((chain, leaf)) =
                                        self.resolve_access_chain(&root, &parts[1..])
                                    {
                                        let mut praw = format!("({base_name})");
                                        for p in &chain {
                                            praw = format!("({praw}).{p}");
                                        }
                                        return auto_box(&praw, Some(leaf.as_str()));
                                    }
                                }
                            } else if base_type == "zz_value" {
                                // Boxed base (boxed struct or dict): chain
                                // runtime field reads. Each level resolves
                                // embedded fields recursively in C, so both
                                // `u.Base.name` and promoted chains work.
                                let mut acc =
                                    format!("zz_object_get_field(&{base_name}, \"{}\")", parts[1]);
                                for part in &parts[2..] {
                                    let tmp = names.fresh("_field_obj");
                                    out.push_str(&format!("    zz_value {tmp} = {acc};\n"));
                                    acc = format!("zz_object_get_field(&{tmp}, \"{part}\")");
                                }
                                return acc;
                            }
                            // For now, only handle 2-level deep fields
                            if parts.len() == 3 && self.is_struct_type_str(&base_type) {
                                let field1 = &parts[1];
                                let field2 = &parts[2];
                                let raw = format!("(({base_name}).{field1}).{field2}");
                                // Walk the chain: base → field1 (struct) → field2 (scalar/struct)
                                // to derive the final field's C type for auto-boxing.
                                let field2_ctype =
                                    self.field_type_from_struct(&base_type, field1).and_then(
                                        |f1_type| self.field_type_from_struct(f1_type, field2),
                                    );
                                return auto_box(&raw, field2_ctype);
                            }
                        }
                    }
                }

                let joined = parts.join(".");
                if let Some(cid) = names.lookup(&joined) {
                    // Check if the variable is a scalar type that can be used directly
                    if let Some(ctype) = names.lookup_type(&joined) {
                        match ctype {
                            "int64_t" | "double" | "bool" => cid.to_string(),
                            _ if self.is_struct_type_str(ctype) => cid.to_string(),
                            // Native callees borrow their arguments (never
                            // retain/release them), so a module global —
                            // always a `Path` after namespace rewriting —
                            // must pass bare like the Ident arm does. A
                            // `zz_clone` here leaks a share: the array's
                            // refs stays above 1, `vec.push`/`vec.insert`
                            // take paths miss their refs==1 fast path, and
                            // every op copies the whole array (O(n²) time
                            // and memory until the process dies).
                            _ if self.native_call_args.get() => cid.to_string(),
                            _ => format!("zz_clone({cid})"),
                        }
                    } else {
                        // Fallback to safe behavior if type unknown
                        format!("zz_clone({cid})")
                    }
                } else {
                    // Math constants (`math.PI`, `std.math.PI`) lower to
                    // float literals — the checker rejects calls, so value
                    // position is the only valid use. Named function
                    // references (`f := path.join`) box the static
                    // function the same way. Anything else unknown stays
                    // unit (the checker rejects it upstream).
                    if let Some(v) = self.static_func_value_path(parts) {
                        return v;
                    }
                    // Module-head aliases (`m.PI` from `import std.math as m`)
                    // rewrite to the canonical path before the const table.
                    if parts.len() > 1 {
                        if let Some(head) = self.import_ns_aliases.get(&parts[0]) {
                            let mut fixed = parts.to_vec();
                            fixed[0] = head.clone();
                            if let Some(v) = super::math_const_c_literal(&fixed.join(".")) {
                                return v;
                            }
                        }
                    }
                    super::math_const_c_literal(&joined).unwrap_or_else(|| "zz_unit()".to_string())
                }
            }
            Expr::Paren { expr, .. } => self.emit_expr(expr, names, out),
            Expr::Is { expr, ty, .. } => {
                // Runtime type test: evaluate `expr` to a zz_value, then
                // replace it with `Bool(tag matches ty)`. Uses a temp so the
                // operand is evaluated exactly once (may have side effects).
                let c = self.emit_expr(expr, names, out);
                let boxed = crate::context::box_scalar_operand(expr, names, &c);
                let tmp = names.fresh("_istv");
                match &ty.kind {
                    zz_frontend::ast::TyKind::Int => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_INT);\n"));
                    }
                    zz_frontend::ast::TyKind::Float => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_FLOAT);\n"));
                    }
                    zz_frontend::ast::TyKind::Bool => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_BOOL);\n"));
                    }
                    zz_frontend::ast::TyKind::Str => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_STR);\n"));
                    }
                    zz_frontend::ast::TyKind::Unit => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_UNIT);\n"));
                    }
                    zz_frontend::ast::TyKind::Array(_) => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_ARRAY);\n"));
                    }
                    zz_frontend::ast::TyKind::Dict(_, _) => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_DICT);\n"));
                    }
                    zz_frontend::ast::TyKind::Func(_, _) => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_FUNC);\n"));
                    }
                    zz_frontend::ast::TyKind::Option(_) => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_OPTION_SOME || {tmp}.tag == ZZ_OPTION_NONE);\n"));
                    }
                    zz_frontend::ast::TyKind::Result(_, _) => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_RESULT_OK || {tmp}.tag == ZZ_RESULT_ERR);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Range" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_RANGE);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Bytes" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_BYTES);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Json" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_JSON);\n"));
                    }
                    zz_frontend::ast::TyKind::Tuple(_) => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_TUPLE);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Object" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_OBJECT);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Chan" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_CHAN);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "TaskJoin" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!(
                            "    {tmp} = zz_bool({tmp}.tag == ZZ_TASK_JOIN);\n"
                        ));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Weak" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_WEAK);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Native" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_NATIVE);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "TcpStream" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!(
                            "    {tmp} = zz_bool({tmp}.tag == ZZ_TCP_STREAM);\n"
                        ));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "TcpListener" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!(
                            "    {tmp} = zz_bool({tmp}.tag == ZZ_TCP_LISTENER);\n"
                        ));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Db" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_DB);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "HttpServer" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!(
                            "    {tmp} = zz_bool({tmp}.tag == ZZ_HTTP_SERVER);\n"
                        ));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "HttpRequest" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!(
                            "    {tmp} = zz_bool({tmp}.tag == ZZ_HTTP_REQUEST);\n"
                        ));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Response" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_RESPONSE);\n"));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "FlatArray" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!(
                            "    {tmp} = zz_bool({tmp}.tag == ZZ_FLAT_ARRAY);\n"
                        ));
                    }
                    zz_frontend::ast::TyKind::Named(n, ..) if n == "Opaque" => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool({tmp}.tag == ZZ_OPAQUE);\n"));
                    }
                    // Void / Ptr / Union / unknown Named: no runtime tag — always false.
                    _ => {
                        out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
                        out.push_str(&format!("    {tmp} = zz_bool(0);\n"));
                    }
                }
                tmp
            }
            Expr::Unary { op, expr, .. } => {
                // Constant folding: evaluate a literal (or const-propagated)
                // operand at compile time. Returns None for non-literal
                // operands or type mismatches that would raise at runtime.
                if let Some(folded) = fold_constant_unary(*op, expr, names) {
                    return folded;
                }
                let v = self.emit_expr(expr, names, out);
                match op {
                    // `zz_neg` / `zz_not` take `zz_value`: box raw scalars
                    // (e.g. a `bool`/`int` local lowers to its C type).
                    // `Pos` is identity — keep the raw form so scalar
                    // arithmetic fast-paths still recognize it.
                    zz_frontend::ast::UnOp::Neg => {
                        format!("zz_neg({})", box_scalar_operand(expr, names, &v))
                    }
                    zz_frontend::ast::UnOp::Pos => v,
                    zz_frontend::ast::UnOp::Not => {
                        format!("zz_not({})", box_scalar_operand(expr, names, &v))
                    }
                    zz_frontend::ast::UnOp::BitNot => {
                        format!("zz_bitnot({})", box_scalar_operand(expr, names, &v))
                    }
                }
            }
            Expr::Binary {
                op,
                left,
                right,
                span,
                ..
            } => {
                // Constant folding: evaluate literal (or const-propagated)
                // operands at compile time, emitting a single boxed constant
                // instead of LoadConst; LoadConst; BinOp. Returns None for
                // non-literal operands or ops that would trap at runtime
                // (int div by zero, negative shift, ...), in which case the
                // normal runtime path is taken.
                if let Some(folded) = fold_constant_expr(*op, left, right, names) {
                    return folded;
                }
                // Strength reduction: `x ** 2` → `x * x`, `x ** 3` →
                // `x * x * x`. The generic pow path boxes both operands
                // and routes through double-precision `dpow` — pure
                // overhead for small literal exponents in tight loops.
                // Only fires for duplication-safe bases (no side effects);
                // variable/complex exponents keep the `dpow` path.
                if matches!(op, zz_frontend::ast::BinOp::Pow) {
                    if let Expr::Int { value, .. } = right.as_ref() {
                        if (*value == 2 || *value == 3) && is_dup_safe(left) {
                            let mk_mul = |a: Expr, b: Expr| Expr::Binary {
                                op: zz_frontend::ast::BinOp::Mul,
                                left: Box::new(a),
                                right: Box::new(b),
                                span: *span,
                                node_id: zz_frontend::ast::NodeId::default(),
                            };
                            let base = (**left).clone();
                            let reduced = if *value == 2 {
                                mk_mul(base.clone(), base)
                            } else {
                                mk_mul(base.clone(), mk_mul(base.clone(), base))
                            };
                            return self.emit_expr(&reduced, names, out);
                        }
                    }
                }
                let l = self.emit_expr(left, names, out);
                // The right operand emits into a side buffer: `&&`/`||`
                // short-circuit, so its statements (index traps, calls)
                // must NOT run when the left side decides the result.
                // Emitting inline (as other operators do) would hoist those
                // statements before the `&&`/`||` and defeat C-level
                // short-circuiting (#239: `len(t)>=8 && t[2]==":"` OOB'd
                // natively on short tokens).
                let mut r_stmts = String::new();
                let r = self.emit_expr(right, names, &mut r_stmts);
                match op {
                    zz_frontend::ast::BinOp::And | zz_frontend::ast::BinOp::Or => {
                        // `_u` raw-bool fast path: when both operands already
                        // lower to raw C `bool` (e.g. numeric comparisons),
                        // short-circuit in C without boxing through
                        // `zz_truthy`. Right-side statements still run only
                        // on the branch that needs them.
                        if self.unboxed_ret.borrow().is_some() {
                            let l_raw = crate::context::raw_scalar_text(left, &l, names);
                            let r_raw = crate::context::raw_scalar_text(right, &r, names);
                            if let (Some((lc, "bool")), Some((rc, "bool"))) = (&l_raw, &r_raw) {
                                let is_and = matches!(op, zz_frontend::ast::BinOp::And);
                                let cop = if is_and { "&&" } else { "||" };
                                if r_stmts.is_empty() {
                                    return format!("(bool)({lc} {cop} {rc})");
                                }
                                let tmp = names.fresh("_bool");
                                out.push_str(&format!("    bool {tmp};\n"));
                                out.push_str(&format!(
                                    "    if ({} ({lc})) {tmp} = {};\n",
                                    if is_and { "!" } else { "" },
                                    if is_and { "false" } else { "true" },
                                ));
                                out.push_str("    else {\n");
                                out.push_str(&r_stmts);
                                out.push_str(&format!("    {tmp} = {rc};\n"));
                                out.push_str("    }\n");
                                return tmp;
                            }
                        }
                        // `zz_truthy` takes `zz_value`: box raw-scalar
                        // operands (e.g. `bool` locals lower to C `bool`)
                        // and raw unboxed structs (e.g. `p && q`).
                        let raw_l = l.clone();
                        let raw_r = r.clone();
                        let l = box_scalar_operand(left, names, &l);
                        let l = self.box_struct_operand(left, l, &raw_l, names, out);
                        let r = box_scalar_operand(right, names, &r);
                        let r = self.box_struct_operand(right, r, &raw_r, names, &mut r_stmts);
                        let is_and = matches!(op, zz_frontend::ast::BinOp::And);
                        let tmp = names.fresh(if is_and { "_and" } else { "_or" });
                        out.push_str(&format!("    zz_value {tmp};\n"));
                        if is_and {
                            out.push_str(&format!(
                                "    if (!zz_truthy({l})) {tmp} = zz_bool(false);\n"
                            ));
                        } else {
                            out.push_str(&format!(
                                "    if (zz_truthy({l})) {tmp} = zz_bool(true);\n"
                            ));
                        }
                        out.push_str("    else {\n");
                        out.push_str(&r_stmts);
                        out.push_str(&format!("    {tmp} = zz_bool(zz_truthy({r}));\n"));
                        out.push_str("    }\n");
                        tmp
                    }
                    zz_frontend::ast::BinOp::Elvis => {
                        // `int(X) ?? default` where X is scalar: `zz_int_cast`
                        // always returns `Some` for int/float inputs, so the
                        // fallback value is dead. Keep emitting its statements
                        // (the VM evaluates the right operand eagerly) and skip
                        // only the unused value read. The saturating helper
                        // reproduces the boxed float→int semantics (NaN→0,
                        // ±∞/out-of-range clamp) instead of the UB of a bare C
                        // cast.
                        out.push_str(&r_stmts);
                        if let Expr::Call { callee, args, .. } = left.as_ref() {
                            if let Expr::Ident { name, .. } = callee.as_ref() {
                                if (name == "int" || name == "std.int") && args.len() == 1 {
                                    let t = scalar_operand_type(&args[0], names);
                                    if matches!(t, Some("int64_t") | Some("double")) {
                                        if let Some(c) = scalar_operand_c(&args[0], names) {
                                            let c = if t == Some("int64_t") {
                                                c
                                            } else {
                                                format!("(int64_t)(zz_i64_sat({c}))")
                                            };
                                            return c;
                                        }
                                    }
                                }
                                // `float(X) ?? default` where X is scalar — the
                                // int mirror: `zz_float_cast` always returns
                                // `Some` for int/float inputs, so the fallback
                                // is dead. Widens int to double; identity for
                                // double.
                                if (name == "float" || name == "std.float") && args.len() == 1 {
                                    let t = scalar_operand_type(&args[0], names);
                                    if matches!(t, Some("int64_t") | Some("double")) {
                                        if let Some(c) = scalar_operand_c(&args[0], names) {
                                            let c = if t == Some("int64_t") {
                                                format!("(double)({c})")
                                            } else {
                                                c
                                            };
                                            return c;
                                        }
                                    }
                                }
                            }
                        }
                        // Boxed fallback (statements were emitted above).
                        let raw_l = l.clone();
                        let raw_r = r.clone();
                        let l = box_scalar_operand(left, names, &l);
                        let l = self.box_struct_operand(left, l, &raw_l, names, out);
                        let r = box_scalar_operand(right, names, &r);
                        let r = self.box_struct_operand(right, r, &raw_r, names, out);
                        let tmp = names.fresh("elvis");
                        // `zz_elvis(left, right)` borrows `left` (reads it
                        // during the call) and releases `right`. The caller
                        // owns `left` and must release it — attach a cleanup
                        // attribute to the temp so it is released exactly once.
                        // For ident lefts, clone first so `elvis21 := v20`'s
                        // cleanup releases `v20`, not the clone.
                        let is_ident_left = matches!(left.as_ref(), Expr::Ident { .. });
                        if is_ident_left {
                            out.push_str(&format!("    zz_value {tmp} __attribute__((cleanup(zz_release))) = zz_clone({l});\n"));
                        } else {
                            out.push_str(&format!(
                                "    zz_value {tmp} __attribute__((cleanup(zz_release))) = {l};\n"
                            ));
                        }
                        format!("zz_elvis({tmp}, {r})")
                    }
                    _ => {
                        out.push_str(&r_stmts);
                        let cop = binop_runtime_op(op);
                        // Check if either operand is a scalar. We treat both scalar-typed locals
                        // AND Int/Float literals as scalar operands so that patterns like
                        // `i + 1` or `count + n` unbox to raw C arithmetic instead of routing
                        // through the boxed `zz_binop` path.
                        let left_type = scalar_operand_type(left, names);
                        let right_type = scalar_operand_type(right, names);
                        // Verified raw texts: classification alone can
                        // disagree with the emission (a specialized call
                        // that fell back to boxed still classifies
                        // scalar). Raw C operators must only see
                        // genuinely-raw operands — anything else routes
                        // through the boxing paths below.
                        let left_raw = crate::context::raw_scalar_text(left, &l, names);
                        let right_raw = crate::context::raw_scalar_text(right, &r, names);
                        // Expr::Field reads of scalar fields (int64_t/double/bool) from
                        // unboxed structs or flat arrays are raw C scalars, but the
                        // free-function classifiers in context.rs lack access to `self`
                        // (the Lowerer) to resolve struct types. Override the
                        // classification here so arithmetic like `sum + arr[k].x` lowers
                        // to raw C instead of boxed `zz_binop`.
                        let mut left_raw = left_raw;
                        let mut right_raw = right_raw;
                        let mut left_type = left_type;
                        let mut right_type = right_type;
                        if let Some((raw, t)) = self.field_read_scalar(left, names) {
                            left_raw = Some((raw, t));
                            left_type = Some(t);
                        }
                        if let Some((raw, t)) = self.field_read_scalar(right, names) {
                            right_raw = Some((raw, t));
                            right_type = Some(t);
                        }
                        // Flat scalar array reads (`arr[i]` on `int64_t *` /
                        // `double *` / `bool *`) are raw C loads wrapped by
                        // the Index lowering; recover the raw text so
                        // `sum + arr[i]` stays raw C instead of boxed
                        // `zz_binop`.
                        if let Some((raw, t)) = self.flat_index_read_scalar(left, &l, names) {
                            left_raw = Some((raw, t));
                            left_type = Some(t);
                        }
                        if let Some((raw, t)) = self.flat_index_read_scalar(right, &r, names) {
                            right_raw = Some((raw, t));
                            right_type = Some(t);
                        }

                        // Both operands are scalars of compatible type:
                        // emit a raw C arithmetic op instead of going
                        // through zz_binop (which would box/unbox each
                        // iteration and dominate tight loops). Comparison
                        // ops on scalars stay boxed because we still
                        // need the result wrapped in a zz_value.
                        let is_arith = matches!(
                            op,
                            zz_frontend::ast::BinOp::Add
                                | zz_frontend::ast::BinOp::Sub
                                | zz_frontend::ast::BinOp::Mul
                                | zz_frontend::ast::BinOp::Div
                                | zz_frontend::ast::BinOp::Rem
                                | zz_frontend::ast::BinOp::BitAnd
                                | zz_frontend::ast::BinOp::BitOr
                                | zz_frontend::ast::BinOp::BitXor
                        );
                        // NOTE: `Shl`/`Shr` deliberately stay out of the raw
                        // path — raw C `<<` on signed overflow / shifts >=
                        // width is UB. They route through `zz_binop`
                        // (`ZZOP_SHL`/`ZZOP_SHR`) which masks `& 63` and
                        // rejects negative counts.
                        if is_arith {
                            // Arena string concatenation: when Add is used on
                            // strings inside a loop, allocate the result on
                            // the arena to avoid heap malloc per iteration.
                            // Flatten `(a + b) + c` into a single
                            // `zz_str_cat3_arena(a, b, c, &arena)` to avoid
                            // the intermediate arena string + extra memcpy
                            // that nested `zz_binop_cat_arena` pays.
                            if matches!(op, zz_frontend::ast::BinOp::Add)
                                && (self.is_string_expr(left, names)
                                    || self.is_string_expr(right, names))
                                && self.arena_for(*span).is_some()
                            {
                                // Arena-allocated concat: the escape analysis
                                // classified this span NonEscaping (loop
                                // arena) or NonEscapingOuter (_func_arena),
                                // so the result cannot dangle at a loop
                                // reset. Avoids a heap malloc per iteration.
                                let arena = self.arena_for(*span).expect("checked above");
                                if let zz_frontend::ast::Expr::Binary {
                                    op: inner_op,
                                    left: ll,
                                    right: lr,
                                    ..
                                } = left.as_ref()
                                {
                                    if matches!(inner_op, zz_frontend::ast::BinOp::Add)
                                        && self.is_string_expr(ll, names)
                                        && self.is_string_expr(lr, names)
                                        && self.is_string_expr(right, names)
                                    {
                                        // Emit the two inner operands into
                                        // scratch buffers so each gets its
                                        // own correct emitted text
                                        // (reusing `&l`/`&r` would pass the
                                        // outer operands' text to the inner
                                        // ones).
                                        let mut ll_stmts = String::new();
                                        let boxed_ll = self.emit_expr(ll, names, &mut ll_stmts);
                                        out.push_str(&ll_stmts);
                                        let mut lr_stmts = String::new();
                                        let boxed_lr = self.emit_expr(lr, names, &mut lr_stmts);
                                        out.push_str(&lr_stmts);
                                        // `right` was already emitted into `r`.
                                        return format!(
                                            "zz_str_cat3_arena({boxed_ll}, {boxed_lr}, {r}, &{arena})"
                                        );
                                    }
                                }
                                let boxed_l = box_scalar_operand(left, names, &l);
                                let boxed_r = box_scalar_operand(right, names, &r);
                                format!("zz_binop_cat_arena({boxed_l}, {boxed_r}, &{arena})")
                            } else if matches!(
                                (&left_raw, &right_raw),
                                (Some((_, "int64_t")), Some((_, "int64_t")),)
                            ) {
                                let c_op = match op {
                                    zz_frontend::ast::BinOp::Add => "+",
                                    zz_frontend::ast::BinOp::Sub => "-",
                                    zz_frontend::ast::BinOp::Mul => "*",
                                    zz_frontend::ast::BinOp::Div => "/",
                                    zz_frontend::ast::BinOp::Rem => "%",
                                    zz_frontend::ast::BinOp::BitAnd => "&",
                                    zz_frontend::ast::BinOp::BitOr => "|",
                                    zz_frontend::ast::BinOp::BitXor => "^",
                                    _ => "+",
                                };
                                let (Some((lc, _)), Some((rc, _))) = (&left_raw, &right_raw) else {
                                    // Guarded by matches! above; unreachable. Fall back to the
                                    // runtime binop so a new IR op never panics the compiler.
                                    let boxed_l = box_scalar_operand(left, names, &l);
                                    let boxed_l =
                                        self.box_struct_operand(left, boxed_l, &l, names, out);
                                    let boxed_r = box_scalar_operand(right, names, &r);
                                    let boxed_r =
                                        self.box_struct_operand(right, boxed_r, &r, names, out);
                                    return format!("zz_binop({c_op}, {boxed_l}, {boxed_r})");
                                };
                                // Div/Rem with a non-zero constant divisor cannot
                                // trap (zero divisor or INT64_MIN / -1), so emit raw
                                // C and keep operands unboxed. Otherwise route
                                // through zz_binop which handles the traps.
                                let div_is_safe_const = matches!(
                                    op,
                                    zz_frontend::ast::BinOp::Div | zz_frontend::ast::BinOp::Rem
                                ) && matches!(
                                    right.as_ref(),
                                    zz_frontend::ast::Expr::Int { value, .. } if *value != 0
                                );
                                if div_is_safe_const {
                                    format!("(int64_t)({lc} {c_op} {rc})")
                                } else if matches!(
                                    op,
                                    zz_frontend::ast::BinOp::Div | zz_frontend::ast::BinOp::Rem
                                ) {
                                    let boxed_l = box_scalar_operand(left, names, &l);
                                    let boxed_l =
                                        self.box_struct_operand(left, boxed_l, &l, names, out);
                                    let boxed_r = box_scalar_operand(right, names, &r);
                                    let boxed_r =
                                        self.box_struct_operand(right, boxed_r, &r, names, out);
                                    format!("zz_binop({cop}, {boxed_l}, {boxed_r})")
                                } else {
                                    format!("(int64_t)({lc} {c_op} {rc})")
                                }
                            } else if matches!(
                                (&left_raw, &right_raw),
                                (Some((_, "double")), Some((_, "double")),)
                            ) {
                                let c_op = match op {
                                    zz_frontend::ast::BinOp::Add => "+",
                                    zz_frontend::ast::BinOp::Sub => "-",
                                    zz_frontend::ast::BinOp::Mul => "*",
                                    zz_frontend::ast::BinOp::Div => "/",
                                    _ => "+",
                                };
                                let (Some((lc, _)), Some((rc, _))) = (&left_raw, &right_raw) else {
                                    // Guarded by matches! above; unreachable. Fall back to the
                                    // runtime binop so a new IR op never panics the compiler.
                                    let boxed_l = box_scalar_operand(left, names, &l);
                                    let boxed_l =
                                        self.box_struct_operand(left, boxed_l, &l, names, out);
                                    let boxed_r = box_scalar_operand(right, names, &r);
                                    let boxed_r =
                                        self.box_struct_operand(right, boxed_r, &r, names, out);
                                    return format!("zz_binop({c_op}, {boxed_l}, {boxed_r})");
                                };
                                if matches!(op, zz_frontend::ast::BinOp::Rem) {
                                    // fmod takes raw C `double`s, not boxed
                                    // `zz_value`s: use the verified raw texts
                                    // `lc`/`rc` (the `Div` arm above does the
                                    // same). `{l}`/`{r}` are boxed emissions
                                    // (e.g. `zz_float(360.0)`) and would fail
                                    // to compile (zz_stdlib `math.mod`:
                                    // `x % 360.0`).
                                    format!("(double)(fmod({lc}, {rc}))")
                                } else {
                                    format!("(double)({lc} {c_op} {rc})")
                                }
                            } else if (left_type == Some("int64_t")
                                || right_type == Some("int64_t"))
                                || (left_type == Some("double") || right_type == Some("double"))
                            {
                                // Both operands are scalar (int64_t and/or double).
                                // Emit raw C arithmetic with casts to double,
                                // avoiding the zz_value box/unbox round-trip through
                                // zz_binop. Only falls back to zz_binop when one
                                // side is boxed (non-scalar) and the other is scalar.
                                if left_type.is_some() && right_type.is_some() {
                                    // left_raw/right_raw already hold the raw C
                                    // text from try_emit_math_native_raw or
                                    // scalar_operand_c; don't re-emit (which
                                    // would double-wrap calls like floor()).
                                    let lc =
                                        left_raw.as_ref().map(|(c, _)| c.clone()).unwrap_or_else(
                                            || scalar_operand_c(left, names).unwrap_or_default(),
                                        );
                                    let rc =
                                        right_raw.as_ref().map(|(c, _)| c.clone()).unwrap_or_else(
                                            || scalar_operand_c(right, names).unwrap_or_default(),
                                        );
                                    // If either side couldn't be emitted as raw C
                                    // (e.g. math.abs which stays boxed), fall
                                    // through to the boxed zz_binop path below.
                                    if lc.is_empty() || rc.is_empty() {
                                        let boxed_l = box_scalar_operand(left, names, &l);
                                        let boxed_l =
                                            self.box_struct_operand(left, boxed_l, &l, names, out);
                                        let boxed_r = box_scalar_operand(right, names, &r);
                                        let boxed_r =
                                            self.box_struct_operand(right, boxed_r, &r, names, out);
                                        return format!("zz_binop({cop}, {boxed_l}, {boxed_r})");
                                    }
                                    let lc = if left_type == Some("int64_t") {
                                        format!("(double)({lc})")
                                    } else {
                                        lc
                                    };
                                    let rc = if right_type == Some("int64_t") {
                                        format!("(double)({rc})")
                                    } else {
                                        rc
                                    };
                                    let c_op = match op {
                                        zz_frontend::ast::BinOp::Add => "+",
                                        zz_frontend::ast::BinOp::Sub => "-",
                                        zz_frontend::ast::BinOp::Mul => "*",
                                        zz_frontend::ast::BinOp::Div => "/",
                                        _ => "+",
                                    };
                                    return format!("(double)({lc} {c_op} {rc})");
                                }
                                // One scalar, one boxed: box both sides and
                                // dispatch through zz_binop.
                                let boxed_l = box_scalar_operand(left, names, &l);
                                let boxed_l =
                                    self.box_struct_operand(left, boxed_l, &l, names, out);
                                let boxed_r = box_scalar_operand(right, names, &r);
                                let boxed_r =
                                    self.box_struct_operand(right, boxed_r, &r, names, out);
                                format!("zz_binop({cop}, {boxed_l}, {boxed_r})")
                            } else {
                                // Neither operand has a known scalar type in
                                // NameCtx, but struct field accesses like
                                // `(v0).width` are raw C scalars that need
                                // boxing for `zz_binop`. Use `box_scalar_operand`
                                // which recognizes the cast pattern. Raw
                                // unboxed structs box to objects here.
                                let boxed_l = box_scalar_operand(left, names, &l);
                                let boxed_l =
                                    self.box_struct_operand(left, boxed_l, &l, names, out);
                                let boxed_r = box_scalar_operand(right, names, &r);
                                let boxed_r =
                                    self.box_struct_operand(right, boxed_r, &r, names, out);
                                format!("zz_binop({cop}, {boxed_l}, {boxed_r})")
                            }
                        } else {
                            // Comparisons / pow / etc: use the boxed path
                            // (result must be zz_value). Also handles
                            // struct field accesses that emit as raw C
                            // scalars, plus raw unboxed structs (e.g.
                            // `Pt{...} == p`, `p == q`) which box to
                            // runtime objects for `zz_binop`.
                            //
                            // Numeric comparisons with verifiably-raw operands
                            // emit raw C directly (`(bool)(a < b)`), avoiding
                            // the zz_binop call + tag dispatch + box/unbox per
                            // comparison. IEEE semantics match the runtime
                            // (`zz_binop` compares doubles the same way);
                            // strings/structs never classify raw, so content
                            // equality keeps the boxed path. Inside a `_u`
                            // body the result is already the raw C bool;
                            // elsewhere it is boxed for the value consumer.
                            if let Some(raw) = self.emit_raw_cmp(op, left, right, &l, &r, names) {
                                if self.unboxed_ret.borrow().is_some() {
                                    return raw;
                                }
                                return format!("zz_bool({raw})");
                            }
                            // Box flat variable-mode enum operands for zz_binop,
                            // which expects zz_value arguments. Flat enums are
                            // zz_enum_X structs, not zz_value, so they must be
                            // boxed before comparison.
                            let boxed_l =
                                if let Some((ename, evariant)) = self.enum_box_name(left, names) {
                                    self.box_enum_operand(&ename, &evariant, &l, names, out)
                                } else if let Some(ename) = self.enum_arg_type(left, names) {
                                    self.box_enum_value(&l, &ename, names, out)
                                } else {
                                    let b = box_scalar_operand(left, names, &l);
                                    self.box_struct_operand(left, b, &l, names, out)
                                };
                            let boxed_r =
                                if let Some((ename, evariant)) = self.enum_box_name(right, names) {
                                    self.box_enum_operand(&ename, &evariant, &r, names, out)
                                } else if let Some(ename) = self.enum_arg_type(right, names) {
                                    self.box_enum_value(&r, &ename, names, out)
                                } else {
                                    let b = box_scalar_operand(right, names, &r);
                                    self.box_struct_operand(right, b, &r, names, out)
                                };
                            format!("zz_binop({cop}, {boxed_l}, {boxed_r})")
                        }
                    }
                }
            }
            Expr::Call {
                callee,
                args,
                named,
                span,
                node_id,
            } => {
                // Enum construction (`Token.IntLit(1)`): consume the checker's
                // variant resolution when present, then fall back to type /
                // enum-table inference for unchecked snippets.
                if let Some(zz_checker::Resolution::VariantId {
                    enum_name, variant, ..
                }) = self.tp.resolution(*node_id).cloned()
                {
                    return self
                        .emit_enum_construction(&enum_name, variant, args, named, names, out);
                }
                let _ = span;
                // Enum construction (`Token.IntLit(1)`) builds a boxed
                // object, not a call. Resolved two ways: precise via the
                // HIR type when available, else by enum name from the HIR
                // table (top-level scripts record no span types, so the
                // name table keeps them working). Both yield to shadowing
                // values, mirroring the checker.
                if let Expr::Path { parts, .. } = callee.as_ref() {
                    if parts.len() >= 2 {
                        let head = parts[..parts.len() - 1].join(".");
                        let variant = parts.last().cloned().unwrap_or_default();
                        // Precise path: ty_at gives the canonical (possibly
                        // qualified) enum name, which matches the tp.enums key.
                        // `head` may be short (`Shape`) while `enum_name` is
                        // qualified (`vm_test.Shape`), so don't compare them.
                        // Guard: `head` must actually be an enum name. A
                        // function call like `ordcall_make(5)` returns `OrdR`
                        // (an enum) but `ordcall_make` is a function, not a
                        // variant — `head = "enum_call_order"` is not an enum,
                        // so `ty_at` returning Enum must not trigger construction.
                        if let Some(zz_checker::Type::Enum(enum_name, _)) =
                            self.ty_at(names, *span).cloned()
                        {
                            if self.tp.enums.keys().any(|k| {
                                let k_last = k.rsplit('.').next().unwrap_or(k);
                                let h_last = head.rsplit('.').next().unwrap_or(&head);
                                k_last == h_last
                            }) {
                                return self.emit_enum_construction(
                                    &enum_name, variant, args, named, names, out,
                                );
                            }
                        }
                        // Name-table fallback for typeless positions. Search
                        // enum keys for a last-segment match on `head`.
                        let head_is_value = names.lookup(&head).is_some();
                        if !head_is_value {
                            if let Some(ename) = self
                                .tp
                                .enums
                                .keys()
                                .find(|k| k.split('.').next_back() == Some(head.as_str()))
                            {
                                let sig = self.tp.enums.get(ename).unwrap();
                                if sig.variants.iter().any(|(v, _)| v == &variant) {
                                    return self.emit_enum_construction(
                                        ename, variant, args, named, names, out,
                                    );
                                }
                            }
                        }
                    }
                }
                // ── Cross-function inlining (Phase 3) ───────────────────
                // Inline small, pure user functions at call sites to
                // eliminate call-frame overhead. Only fires for:
                //   - Direct Ident callees to known user functions
                //   - Functions with exactly 1 statement: `return <expr>`
                //   - `<expr>` side-effect-free (literals, idents, scalar
                //     binops, calls to scalar-specialized fns, field access)
                //   - ≤ 3 params, arity matches, not recursive, not a method
                //   - No named args
                if let Some(inlined) = self.try_inline_user_func(callee, args, named, names, out) {
                    return inlined;
                }
                self.emit_call(
                    callee,
                    args,
                    named,
                    *node_id,
                    *span,
                    names,
                    out,
                    stmt_direct,
                )
            }
            Expr::While {
                cond, body, span, ..
            } => {
                // Loops whose body contains non-escaping allocations get a
                // loop-scoped sub-arena, exactly like `for` loops: the buffer
                // is reset at the end of every iteration so per-iteration
                // allocations are reused instead of growing the heap.
                // Skipped in green closures (stack arenas cannot survive
                // a suspend; heap-only there).
                // The declaration/init is emitted lazily (see the `for`
                // lowering): a body whose allocations were optimized away
                // (e.g. flat pushes) must not pay a per-iteration reset.
                let arena_decl_at = out.len();
                let loop_arena: Option<(String, usize)> =
                    if !self.green_active() && self.escape.loop_spans.contains(span) {
                        let ac = names.bump_counter();
                        let name = format!("_loop_arena{ac}");
                        let alloc_count = count_allocating_exprs(body);
                        let arena_size = (alloc_count * 128).max(65536);
                        Some((name, arena_size))
                    } else {
                        None
                    };
                if let Some((name, _)) = &loop_arena {
                    self.loop_arenas.borrow_mut().push(name.clone());
                    *self.current_loop_arena.borrow_mut() = Some(name.clone());
                }
                // Detect while -> for conversion: `while i < bound { ... i = i + 1 }`
                // where i starts at 0. Converting to a for loop lets clang's loop
                // vectorizer recognize the canonical induction-variable pattern.
                let for_style: Option<(String, String, String)> = if !self.green_active() {
                    if let Expr::Binary {
                        op: BinOp::Lt,
                        left,
                        right,
                        ..
                    } = cond.as_ref()
                    {
                        if let Expr::Ident { name: idx_name, .. } = left.as_ref() {
                            if self.zero_init_loop_vars.borrow().contains(idx_name)
                                && !names.resolves_to_global(idx_name)
                            {
                                // Check body ends with idx = idx + 1 or idx += 1
                                let last_is_incr = body.stmts.last().is_some_and(|stmt| {
                                    match stmt {
                                        Stmt::Assign { target, value, .. } => {
                                            matches!(target, Expr::Ident { name, .. } if name == idx_name)
                                                && matches!(value, Expr::Binary {
                                                    op: BinOp::Add,
                                                    left,
                                                    right,
                                                    ..
                                                } if matches!(left.as_ref(), Expr::Ident { name, .. } if name == idx_name)
                                                    && matches!(right.as_ref(), Expr::Int { value: 1, .. }))
                                        }
                                        Stmt::CompoundAssign { target, op, value, .. } => {
                                            matches!(target, Expr::Ident { name, .. } if name == idx_name)
                                                && matches!(op, BinOp::Add)
                                                && matches!(value, Expr::Int { value: 1, .. })
                                        }
                                        _ => false,
                                    }
                                });
                                if last_is_incr {
                                    let mut scratch = String::new();
                                    let limit = self.emit_expr(right, names, &mut scratch);
                                    // Unbox `len(arr)` → `zz_int(N)` to raw `N` for the for-header.
                                    // Only convert `while` → `for` when the bound unboxes to a raw
                                    // scalar (`zz_int(N)`/`zz_float(N)`/`zz_bool(N)`). Complex boxed
                                    // bounds (e.g. `len(rows) - 1` on a boxed array, emitted as
                                    // `zz_binop(...)`) can't be compared to an `int64_t` loop var,
                                    // so fall back to a plain while loop.
                                    let mut limit = ["zz_int(", "zz_float(", "zz_bool("]
                                        .iter()
                                        .find_map(|prefix| {
                                            limit
                                                .strip_prefix(prefix)
                                                .and_then(|s| s.strip_suffix(')'))
                                                .map(|s| s.to_string())
                                        })
                                        .unwrap_or_else(|| limit.clone());
                                    // Unbox a boxed `int` from an `Option` payload
                                    // (e.g. `int(y)` → `.some(ni)`). At codegen
                                    // level it lowers to `zz_clone(v)`, whose
                                    // runtime representation is `zz_value` not
                                    // `int64_t`. Unbox to `.i` for use as the
                                    // int64_t loop bound. Without this the
                                    // for-header becomes `int64_t < zz_value`,
                                    // which clang rejects (e.g. `math.pow`'s
                                    // negative-base integer-exponent branch).
                                    if let Some(inner) = limit
                                        .strip_prefix("zz_clone(")
                                        .and_then(|s| s.strip_suffix(')'))
                                    {
                                        limit = format!("(zz_clone({inner})).i");
                                    }
                                    // Complex boxed bounds (e.g. `len(rows) - 1`
                                    // on a boxed array, emitted as `zz_binop(...)`)
                                    // can't be compared to an `int64_t` loop var,
                                    // so fall back to a plain while loop.
                                    if limit.starts_with("zz_") {
                                        None
                                    } else {
                                        // Use the existing C id for the loop var so the body
                                        // (which references that id) stays in sync with the
                                        // for-loop header. `k := 0` already assigned `v13`;
                                        // we must write `for (int64_t v13 = 0; ...)`, not
                                        // `for (int64_t k = 0; ...)` with the body using `v13`.
                                        let cid = names
                                            .lookup(idx_name)
                                            .map(str::to_string)
                                            .unwrap_or_else(|| idx_name.clone());
                                        Some((idx_name.clone(), cid, limit))
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                // Capture the insertion point right before the loop header
                let while_decl_at = out.len();
                if let Some((_idx_name, ref cid, ref limit_text)) = &for_style {
                    out.push_str(&format!(
                        "    for (int64_t {cid} = 0; {cid} < {limit_text}; {cid}++) {{\n"
                    ));
                } else {
                    out.push_str("    while (1) {\n");
                }
                // Cooperative safepoint at the loop top (mirrors the VM's
                // `Op::Safepoint`): budget-guarded `zz_safepoint()` yields
                // the OS thread on quantum expiry so sibling AOT task
                // threads get scheduled. Elided for concurrency-free
                // programs (see `needs_safepoint`).
                self.emit_safepoint(out, "        ");
                // Literal-length/index-forwarding knowledge (`len(arr)` →
                // arity, `arr[0]` → element text) is only valid in
                // straight-line flow. A `while` condition re-runs every
                // iteration while the body may reassign the variable, so
                // pre-loop knowledge would bake a stale constant into the
                // guard (#350: `len(arr) < 5` folded to `0 < 5` while the
                // body grew the array via `vec.push`). Drop it before the
                // condition; in-body re-establishment (fresh literals)
                // still folds within the iteration.
                names.clear_array_lens();
                // Stale pre-loop constants (e.g. `x := 1` above this loop)
                // must not be folded into this re-evaluated guard (#350
                // analog for const propagation): `while x < 10 { x = x + 1 }`
                // would otherwise bake `true` and loop forever.
                names.clear_const_vals();
                // Track while-loop bound for bounds-check elimination:
                // `while j < n { ... }` means j < n inside the body, so
                // `arr[j]` with arr.len == n is provably in bounds. Recorded
                // once the body scope opens so it retires with the loop.
                let (mut while_bound_var, mut while_bound_limit) = (String::new(), String::new());
                if let Expr::Binary {
                    op: zz_frontend::ast::BinOp::Lt,
                    left,
                    right,
                    ..
                } = cond.as_ref()
                {
                    // `while j < n` → `j < n` bound for bounds elimination.
                    // `while i * i < n` → `i < n` bound (i*i < n implies i < n
                    // for i >= 0, which holds since i starts at 0 and grows).
                    let (bound_var, limit_text) = match left.as_ref() {
                        Expr::Ident { name, .. } => {
                            let mut scratch = String::new();
                            let limit = self.emit_expr(right, names, &mut scratch);
                            // Record array length for bounds-check elimination:
                            // `while i < len(arr) { arr[i] ... }` → arr[i] is
                            // provably in bounds because i < len(arr).
                            Self::record_array_len_for_loop_bound(right, names, &limit);
                            // Pointer arithmetic for `while` loops:
                            // `while i < len(arr) { ... arr[i] ... }` →
                            // `T *restrict ptr = arr; while (...) { *ptr; ptr += 1 }`.
                            // Only fires when the array is a flat scalar buffer,
                            // the loop var starts at 0, is not written/shadowed,
                            // and the body does not mutate or alias the array.
                            if !self.green_active()
                                && self.zero_init_loop_vars.borrow().contains(name)
                                && !names.resolves_to_global(name)
                            {
                                if let Expr::Call { callee, args, .. } = right.as_ref() {
                                    if let Expr::Ident {
                                        name: callee_name, ..
                                    } = callee.as_ref()
                                    {
                                        if callee_name == "len" && args.len() == 1 {
                                            #[allow(clippy::collapsible_if)]
                                            if let Expr::Ident { name: arr_name, .. } = &args[0] {
                                                if let Some(ctype) = names.lookup_type(arr_name) {
                                                    if ctype == "bool *"
                                                        || ctype == "int64_t *"
                                                        || ctype == "double *"
                                                    {
                                                        if !names.resolves_to_global(arr_name)
                                                            && !super::stmt::block_mutates_or_aliases_ident(
                                                                body,
                                                                arr_name,
                                                            )
                                                        {
                                                            let arr_cid = names
                                                                .lookup(arr_name)
                                                                .map(str::to_string)
                                                                .unwrap_or_else(|| arr_name.clone());
                                                            let elem_ctype =
                                                                ctype
                                                                    .strip_suffix(" *")
                                                                    .unwrap_or(ctype)
                                                                    .to_string();
                                                            let ptr_name =
                                                                names.fresh("_ptr");
                                                            out.insert_str(
                                                                while_decl_at,
                                                                &format!(
                                                                    "    {elem_ctype} *restrict {ptr_name} = {arr_cid};\n"
                                                                ),
                                                            );
                                                            self.push_flat_read_ptr(
                                                                &arr_cid,
                                                                ptr_name.as_str(),
                                                                name.as_str(),
                                                                elem_ctype.as_str(),
                                                            );
                                                            // Pop the binding after
                                                            // the loop body is emitted.
                                                            self.while_read_ptr_pop.set(true);
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            let cid = names
                                .lookup(name)
                                .map(str::to_string)
                                .unwrap_or_else(|| name.clone());
                            // `while i < len(arr)` also enables pointer-arithmetic
                            // read optimization; `for_style` is set below.
                            (cid.clone(), limit)
                        }
                        Expr::Binary {
                            op: zz_frontend::ast::BinOp::Mul,
                            left: l,
                            right: _r,
                            ..
                        } if matches!(l.as_ref(), Expr::Ident { .. }) => {
                            if let Expr::Ident { name, .. } = l.as_ref() {
                                let mut scratch = String::new();
                                let limit = self.emit_expr(right, names, &mut scratch);
                                Self::record_array_len_for_loop_bound(right, names, &limit);
                                (name.clone(), limit)
                            } else {
                                (String::new(), String::new())
                            }
                        }
                        _ => (String::new(), String::new()),
                    };
                    while_bound_var = bound_var;
                    while_bound_limit = limit_text;
                }
                let c = self.emit_expr(cond, names, out);
                // While conditions: if the condition is already a raw C scalar
                // (comparison, flat bool read), test it directly without
                // zz_truthy()/zz_bool() wrapping. Fall back to boxed path
                // otherwise. Skipped when converted to a for loop (condition
                // is in the header).
                if for_style.is_none() {
                    match crate::context::raw_scalar_text(cond, &c, names) {
                        Some((raw, "bool")) => {
                            out.push_str(&format!("        if (!{raw}) break;\n"));
                        }
                        Some((raw, "double")) => {
                            out.push_str(&format!(
                                "        if (!zz_truthy(zz_float({raw}))) break;\n"
                            ));
                        }
                        Some((raw, _)) => {
                            out.push_str(&format!(
                                "        if (!zz_truthy(zz_int({raw}))) break;\n"
                            ));
                        }
                        None => {
                            let c = box_scalar_operand(cond, names, &c);
                            // Flat bool array reads emit a raw C bool — use it
                            // directly instead of boxing through zz_truthy().
                            // Simple identifiers (_idxv10, etc.) hold boxed
                            // zz_value and need zz_truthy(). emit_expr wraps
                            // call results in parens, so strip leading '('
                            // before checking for zz_ prefix.
                            let c_trim = c.trim_start_matches('(');
                            if c_trim.starts_with("zz_") || crate::context::is_simple_ident(c_trim)
                            {
                                out.push_str(&format!("        if (!zz_truthy({c})) break;\n"));
                            } else {
                                out.push_str(&format!("        if (!{c}) break;\n"));
                            }
                        }
                    }
                }
                // Lexical scope for the body (same push/pop_scope
                // discipline as for-loop bodies and value blocks):
                // shadowing declarations must not leak past the braces.
                // The marker additionally releases body-declared heap
                // locals at the bottom of every iteration.
                let while_scope = self.loop_scope_begin(names);
                if !while_bound_var.is_empty() {
                    names.set_loop_bound(while_bound_var, while_bound_limit);
                }
                // Enter the loop scope so statement lowering can tell
                // body-declared locals (released by `loop_scope_end`) from
                // function-scope locals (released by their `cleanup`
                // attribute). Without this, a `while` body local would get
                // both release sites and `zz_release` would double-free.
                // Track the scope for local-cleanup decisions only.
                self.loop_scope_depth.set(self.loop_scope_depth.get() + 1);
                // Reset per-iteration accumulator names so redeclared
                // accumulators (e.g. `row := ""` at loop top) get hoisted
                // again every iteration instead of being skipped due to a
                // stale entry from a previous iteration.
                self.accumulated_names.borrow_mut().clear();
                // Loop body is never a function tail.
                names.current_loop_depth += 1;
                // When converted to a for loop, the increment (i = i + 1)
                // is in the header, so skip it in the body.
                let body_stmts: Vec<&Stmt> = if let Some((ref idx_name, ..)) = &for_style {
                    let stmts: Vec<&Stmt> = body.stmts.iter().collect();
                    if let Some(last) = stmts.last() {
                        let _is_incr = match last {
                            Stmt::Assign { target, value, .. } => {
                                matches!(target, Expr::Ident { name, .. } if name == idx_name)
                                    && matches!(value, Expr::Binary { op: BinOp::Add, left, right, .. }
                                        if matches!(left.as_ref(), Expr::Ident { name, .. } if name == idx_name)
                                        && matches!(right.as_ref(), Expr::Int { value: 1, .. }))
                            }
                            Stmt::CompoundAssign {
                                target, op, value, ..
                            } => {
                                matches!(target, Expr::Ident { name, .. } if name == idx_name)
                                    && matches!(op, BinOp::Add)
                                    && matches!(value, Expr::Int { value: 1, .. })
                            }
                            _ => false,
                        };
                        if _is_incr {
                            stmts[..stmts.len() - 1].to_vec()
                        } else {
                            stmts
                        }
                    } else {
                        stmts
                    }
                } else {
                    body.stmts.iter().collect()
                };
                for bstmt in &body_stmts {
                    self.emit_stmt(bstmt, names, out, false);
                }
                // Advance the read pointer once per iteration so it stays
                // in sync with the loop induction variable.
                if let Some(last) = self.flat_read_ptrs.borrow().last() {
                    out.push_str(&format!("        {} += 1;\n", last.ptr_name));
                }
                names.current_loop_depth -= 1;
                self.loop_scope_depth.set(self.loop_scope_depth.get() - 1);
                self.loop_scope_end(names, out, while_scope);
                // End-of-body literal knowledge must not escape the loop:
                // a later iteration re-enters through the guard (already
                // cleared above), and zero-trip loops skip the body
                // entirely, so post-loop reads re-evaluate at runtime.
                names.clear_array_lens();
                let arena_used = loop_arena
                    .as_ref()
                    .is_some_and(|(name, _)| out[arena_decl_at..].contains(name.as_str()));
                if let Some((name, arena_size)) = &loop_arena {
                    self.loop_arenas.borrow_mut().pop();
                    *self.current_loop_arena.borrow_mut() =
                        self.loop_arenas.borrow().last().cloned();
                    if arena_used {
                        out.insert_str(
                            arena_decl_at,
                            &format!(
                                "    zz_arena {name};\n    zz_arena_init(&{name}, {arena_size});\n"
                            ),
                        );
                        out.push_str(&format!("        zz_arena_reset(&{name});\n"));
                    }
                }
                out.push_str("    }\n");
                // Pop the read-pointer binding pushed before the loop body.
                if self.while_read_ptr_pop.replace(false) {
                    self.pop_flat_read_ptr();
                }
                if arena_used {
                    if let Some((name, _)) = &loop_arena {
                        out.push_str(&format!("    zz_arena_destroy(&{name});\n"));
                    }
                }
                // Clear zero-init tracking so stale entries don't leak
                // into unrelated loops after this while loop ends.
                self.zero_init_loop_vars.borrow_mut().clear();
                "zz_unit()".to_string()
            }
            Expr::If {
                cond, then, els, ..
            } => {
                // Value-position if: every branch assigns its tail value
                // into a shared temp (statement position discards it).
                // Chained `else if` arrives as a bare If — recurse so
                // nested branches emit instead of collapsing to unit.
                // The condition always evaluates in non-void context
                // (a mutating call there keeps its value); the arms
                // inherit the ambient context, so statement-position
                // `if/else` (void) lowers pushes in-place instead of
                // discarding copy-on-write results (#427).
                let saved_void = *self.void_context.borrow();
                *self.void_context.borrow_mut() = false;
                let c = self.emit_expr(cond, names, out);
                *self.void_context.borrow_mut() = saved_void;
                // `_u` fast path: a raw scalar condition tests directly
                // (`zz_truthy` on `int`/`float` is `!= 0`, matching the
                // runtime). Boxed mode keeps `zz_truthy` byte-identical.
                let c = if self.unboxed_ret.borrow().is_some() {
                    match crate::context::raw_scalar_text(cond, &c, names) {
                        Some((raw, "bool")) => raw,
                        Some((raw, "double")) => format!("({raw} != 0.0)"),
                        Some((raw, _)) => format!("({raw} != 0)"),
                        None => {
                            let c = box_scalar_operand(cond, names, &c);
                            // Flat bool array reads emit a raw C bool — test
                            // directly instead of boxing through zz_truthy().
                            // Simple identifiers (_idxv10, etc.) hold boxed
                            // zz_value and need zz_truthy(). emit_expr wraps
                            // call results in parens, so strip leading '('
                            // before checking for zz_ prefix.
                            let c_trim = c.trim_start_matches('(');
                            if c_trim.starts_with("zz_") || crate::context::is_simple_ident(c_trim)
                            {
                                format!("zz_truthy({c})")
                            } else {
                                c
                            }
                        }
                    }
                } else {
                    // Raw scalar conditions (comparisons, flat bool reads)
                    // test directly without zz_truthy()/zz_bool() wrapping.
                    // Fall back to the boxed path otherwise.
                    match crate::context::raw_scalar_text(cond, &c, names) {
                        Some((raw, "bool")) => raw,
                        Some((raw, "double")) => format!("zz_truthy(zz_float({raw}))"),
                        Some((raw, _)) => format!("zz_truthy(zz_int({raw}))"),
                        None => {
                            let c = box_scalar_operand(cond, names, &c);
                            // Flat bool array reads emit a raw C bool — test directly
                            // instead of boxing through zz_truthy().
                            // Simple identifiers (_idxv10, etc.) hold boxed zz_value
                            // and need zz_truthy(). emit_expr wraps call results in
                            // parens, so strip leading '(' before checking for zz_
                            // prefix.
                            let c_trim = c.trim_start_matches('(');
                            if c_trim.starts_with("zz_") || crate::context::is_simple_ident(c_trim)
                            {
                                format!("zz_truthy({c})")
                            } else {
                                c
                            }
                        }
                    }
                };
                let tmp = names.fresh("_ifv");
                out.push_str(&format!("    zz_value {tmp} = zz_unit();\n"));
                out.push_str(&format!("    if ({c}) {{\n"));
                let then_tail_ty = self.block_tail_scalar_type(then, names);
                let tv = self.emit_block_value(then, names, out);
                let tv = crate::context::box_emitted_scalar(&tv, then_tail_ty, names);
                out.push_str(&format!("        {tmp} = {tv};\n"));
                if let Some(el) = els {
                    out.push_str("    } else {\n");
                    let (ev, else_tail_ty) = match el.as_ref() {
                        Expr::Block(b) => {
                            let ty = self.block_tail_scalar_type(b, names);
                            (self.emit_block_value(b, names, out), ty)
                        }
                        other => (
                            self.emit_expr(other, names, out),
                            crate::context::scalar_operand_type(other, names),
                        ),
                    };
                    let ev = crate::context::box_emitted_scalar(&ev, else_tail_ty, names);
                    out.push_str(&format!("        {tmp} = {ev};\n"));
                    out.push_str("    }\n");
                } else {
                    out.push_str("    }\n");
                }
                // Branch join: `then`/`else` may have bound the same name
                // to different literals (or only one side ran), so
                // literal-length knowledge from either path is unsound
                // past the merge — post-`if` reads re-evaluate at runtime.
                names.clear_array_lens();
                tmp
            }
            Expr::Block(b) => {
                // Value-position block: evaluate statements, yield the tail
                // (see emit_block_value; statement-position emit_block
                // truncates `__tail` so inner temps never leak there).
                self.emit_block_value(b, names, out)
            }
            Expr::Range { start, end, .. } => {
                let s = self.emit_expr(start, names, out);
                let en = self.emit_expr(end, names, out);
                format!("zz_range_build({s}, {en})")
            }
            Expr::Index { obj, index, .. } => {
                // `obj[idx]` — runtime-dispatched read (arrays/dicts).
                // Stack-literal forwarding (SROA): `arr[lit]` where `arr`
                // is bound to a pure-scalar literal in straight-line code
                // reads the element's raw C expression directly — no
                // `zz_index_get` call, no bounds-check temp. Returned
                // pre-boxed (`zz_int(…)` etc.) so the boxed `zz_value`
                // contract holds at every use site; scalar contexts
                // re-derive the raw text through the classifier arms
                // (which stay raw end to end, e.g. in `a + arr[0]`).
                if let (Expr::Ident { name, .. }, Expr::Int { value, .. }) =
                    (obj.as_ref(), index.as_ref())
                {
                    if let Some((raw, t)) = names.stack_array_elem(name, *value) {
                        let ctor = match t {
                            "double" => "zz_float",
                            "bool" => "zz_bool",
                            _ => "zz_int",
                        };
                        return format!("{ctor}({raw})");
                    }
                }
                // Nested flat rows: `rows[i][j]` where `rows` is the
                // `zz_flat_row *` inferred layout. The outer read loads the
                // row handle (bounds-checked and trapped exactly like a
                // scalar flat array), then the element is a direct load from
                // the row buffer. `bool` stays raw so `if a[i][j]` skips
                // `zz_truthy`, mirroring the flat scalar bool path.
                if let Expr::Index {
                    obj: root,
                    index: i_expr,
                    ..
                } = obj.as_ref()
                {
                    if let Some((rows_name, inner)) = self.flat_rows_receiver(root, names) {
                        if let (Some(buf_cid), Some(len_cid)) = (
                            names.lookup(&rows_name).map(str::to_string),
                            names
                                .lookup(&format!("{rows_name}_len"))
                                .map(str::to_string),
                        ) {
                            let func = names.current_scope.clone();
                            let i_chk =
                                self.flat_index_checked(i_expr, &len_cid, &func, names, out);
                            let rtmp = names.fresh("_frow");
                            out.push_str(&format!(
                                "    zz_flat_row {rtmp} = ({buf_cid})[{i_chk}];\n"
                            ));
                            let j_chk = self.flat_index_checked(
                                index,
                                &format!("({rtmp}).len"),
                                &func,
                                names,
                                out,
                            );
                            let raw = format!("(({inner} *)({rtmp}).data)[{j_chk}]");
                            if inner == "bool" {
                                return raw;
                            }
                            return auto_box(&raw, Some(inner.as_str()));
                        }
                    }
                }
                // Pointer arithmetic fast path: if we're in a `for i in 0..len(arr)`
                // loop with an active read-pointer binding for this (array, index)
                // pair, emit `*ptr` instead of `arr[i]`. clang can vectorize pointer
                // walks much better than indexed access with bounds checks.
                if let Expr::Ident { name: idx_name, .. } = index.as_ref() {
                    if let Expr::Ident { name: arr_name, .. } = obj.as_ref() {
                        if let Some(arr_cid) = names.lookup(arr_name) {
                            if let Some(ptr_name) = self.flat_read_ptr_for(arr_cid, idx_name) {
                                return format!("*{}", ptr_name);
                            }
                        }
                    }
                }
                // Flat scalar array index: `arr[k]` where `arr` is `[int]`/`[float]`/`[bool]`
                // → direct `({cid})[{i}]` read, no `zz_index_get` bounds-check/clone.
                // Handles both `arr[k]` (Ident) and `ns.arr[k]` (Path for namespaced globals).
                //
                // Bounds-check elimination: if the index variable is a loop
                // variable bounded by `limit` (from `for i in 0..limit`) and
                // the array's length equals `limit` (from `[x for _ in 0..limit]`),
                // then `arr[i]` is provably in bounds and we elide `zz_flat_index`.
                if let Some((arr_name, elem_ctype)) = self.flat_index_receiver(obj, names) {
                    // Guard the C-id lookup: if the array has no registered C
                    // id (unusual but possible for flat_backing buffers), fall
                    // through to the boxed `zz_index_get` path instead of
                    // panicking.
                    let arr_cid = names.lookup(arr_name.as_str()).unwrap_or("").to_string();
                    if arr_cid.is_empty() {
                        // No registered C id for this flat array: fall through
                        // to the boxed `zz_index_get` path below.
                    } else {
                        let idx_raw = self.flat_index_expr(index, names, out);
                        let func = names.current_scope.clone();

                        // Resolve array length: flat locals track the live length in
                        // `{name}_len` (a `push` can grow the buffer, so the static
                        // comprehension bound in `array_len_exprs` is only valid for
                        // bounds-check elimination). Other flat buffers prefer the
                        // raw bound expression from the list comprehension, then the
                        // `{name}_len` counter.
                        let len_cid = if names.flat_locals.contains(arr_name.as_str()) {
                            names.lookup_or_name(&format!("{}_len", arr_name))
                        } else {
                            names
                                .array_len_exprs
                                .get(arr_name.as_str())
                                .cloned()
                                .unwrap_or_else(|| {
                                    names.lookup_or_name(&format!("{}_len", arr_name))
                                })
                        };

                        // Check bounds-check elimination: index var bounded by array length.
                        let bounds_eliminated = match index.as_ref() {
                            zz_frontend::ast::Expr::Ident { name, .. } => {
                                if let Some(bound) = names.loop_bounds.get(name) {
                                    if let Some(len_expr) =
                                        names.array_len_exprs.get(arr_name.as_str())
                                    {
                                        bound == len_expr
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                }
                            }
                            // `a[i * n + k]` on an `n * n` buffer with `i < n`
                            // and `k < n` is provably in bounds.
                            _ => crate::context::flat_arith_index_in_bounds(
                                index.as_ref(),
                                arr_name.as_str(),
                                names,
                            ),
                        };

                        let raw = if bounds_eliminated {
                            // Direct access: no bounds check needed.
                            format!("({arr_cid})[{idx_raw}]")
                        } else {
                            format!(
                                "({arr_cid})[{}]",
                                self.flat_index_wrap(index, &idx_raw, &len_cid, &func, names)
                            )
                        };
                        // For flat bool arrays, return the raw C bool instead of
                        // boxing it via zz_bool(). The caller (if/while condition)
                        // can use the raw bool directly without zz_truthy().
                        if elem_ctype == "bool" {
                            return raw;
                        }
                        return auto_box(&raw, Some(elem_ctype.as_str()));
                    }
                }
                // Two fast-paths over the naive
                // `zz_call_native2(zz_index_get, zz_clone(o), boxed_i)`:
                //   1. Plain Ident receivers pass borrowed: zz_index_get
                //      never releases or stores its object argument, so
                //      the atomic retain per load is pure overhead.
                //   2. Direct `zz_index_get` call (now static inline in
                //      collections.h) instead of the native-call shim.
                // Error behavior is unchanged: the shim ignored *err, and
                // the temp err here is likewise unread.
                let o = match obj.as_ref() {
                    Expr::Ident { name, .. } => names
                        .lookup(name)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| self.emit_expr(obj, names, out)),
                    _ => self.emit_expr(obj, names, out),
                };
                let i = self.emit_expr(index, names, out);

                // Flat array index: `arr[i]` where arr is a flat array local.
                // The object is a raw pointer (flat buffer), not a zz_value, so
                // `zz_value _idxo = {o};` would be a C type error. Handle directly
                // with bounds-checked buffer access and element boxing.
                if let Expr::Ident { name, .. } = obj.as_ref() {
                    if names.flat_locals.contains(name) {
                        let arr_cid = names
                            .lookup(name)
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| name.clone());
                        let len_cid = names
                            .lookup(&format!("{name}_len"))
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| name.clone());
                        let i_boxed = self.box_index_arg(index, i, names);
                        let err_tmp = names.fresh("_idxe");
                        let tmp = names.fresh("_idxv");
                        let idx_tmp = names.fresh("_idxi");
                        let elem_c_type = names
                            .lookup_type(name)
                            .map(|t| t.strip_suffix(" *").unwrap_or(t).to_string())
                            .unwrap_or_else(|| "zz_value".to_string());
                        out.push_str(&format!("    zz_value {idx_tmp} = {i_boxed};\n"));
                        out.push_str(&format!("    int {err_tmp} = 0;\n"));
                        out.push_str(&format!(
                            "    if ({idx_tmp}.i < 0 || {idx_tmp}.i >= {len_cid}) {{ {err_tmp} = 1; }}\n"
                        ));
                        if elem_c_type.starts_with("zz_struct_") {
                            // Struct element: box using zz_object_new + zz_object_set_field.
                            // Resolve the struct name from the mangled C type.
                            let mangled_suffix =
                                elem_c_type.strip_prefix("zz_struct_").unwrap_or("");
                            let struct_name = self
                                .tp
                                .structs
                                .keys()
                                .find(|k| mangle(k) == mangled_suffix)
                                .cloned();
                            if let Some(struct_name) = struct_name {
                                if let Some(sig) = self.tp.structs.get(&struct_name) {
                                    let n = sig.fields.len();
                                    let names_arr_tmp = names.fresh("__field_names");
                                    out.push_str(&format!("    zz_value {names_arr_tmp}[{n}];\n"));
                                    for (field_idx, (fname, _)) in sig.fields.iter().enumerate() {
                                        out.push_str(&format!(
                                            "    {names_arr_tmp}[{field_idx}] = zz_str_static(\"{fname}\");\n"
                                        ));
                                    }
                                    let obj_tmp = names.fresh("__obj");
                                    out.push_str(&format!(
                                        "    zz_value {obj_tmp} = zz_object_new(\"{struct_name}\", {names_arr_tmp}, {n});\n"
                                    ));
                                    for (fname, fty) in sig.fields.iter() {
                                        let field_val = match fty {
                                            zz_checker::Type::Int => {
                                                format!("zz_int(({arr_cid})[{idx_tmp}.i].{fname})")
                                            }
                                            zz_checker::Type::Float => format!(
                                                "zz_float(({arr_cid})[{idx_tmp}.i].{fname})"
                                            ),
                                            zz_checker::Type::Bool => {
                                                format!("zz_bool(({arr_cid})[{idx_tmp}.i].{fname})")
                                            }
                                            _ => "zz_unit()".to_string(),
                                        };
                                        out.push_str(&format!(
                                            "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {field_val});\n"
                                        ));
                                    }
                                    out.push_str(&format!("    zz_value {tmp} = {obj_tmp};\n"));
                                } else {
                                    out.push_str(&format!("    zz_value {tmp} = zz_unit();\n"));
                                }
                            } else {
                                out.push_str(&format!("    zz_value {tmp} = zz_unit();\n"));
                            }
                        } else {
                            // Scalar element: auto_box the raw element read.
                            out.push_str(&format!(
                                "    zz_value {tmp} = {};\n",
                                crate::context::auto_box(
                                    &format!("({arr_cid})[{idx_tmp}.i]"),
                                    Some(elem_c_type.as_str())
                                )
                            ));
                        }
                        out.push_str(&format!(
                            "    if ({err_tmp}) {{ zz_index_trap_flat({idx_tmp}.i, {len_cid}, \"{}\"); }}\n",
                            Self::c_escape(&names.current_scope.clone())
                        ));
                        return tmp;
                    }
                }

                // Bounds-check elimination for boxed arrays:
                // `for k in 0..n { ... flags[k] ... }` where flags.len == n
                // → direct `zz_array_get_raw(o.arr, i)` with no bounds branch.
                let bounds_eliminated = match index.as_ref() {
                    zz_frontend::ast::Expr::Ident { name, .. } => {
                        if let Some(bound) = names.loop_bounds.get(name) {
                            // Check if arr's length equals the loop bound.
                            // `array_len_exprs` tracks arrays created by
                            // `[x for _ in 0..limit]` list comprehensions.
                            // Only arrays may skip the bounds check via
                            // `zz_array_get_raw`: a `str` bounded by `len(t)`
                            // must go through `zz_index_get` (→ `zz_str_get`),
                            // otherwise `t[i]` reads `.arr` on a str `zz_value`.
                            if let Some(arr_name) = match obj.as_ref() {
                                Expr::Ident { name, .. } => Some(name.clone()),
                                _ => None,
                            } {
                                let is_array = matches!(
                                    names.checker_types.get(&arr_name),
                                    Some(zz_checker::Type::Array(_))
                                );
                                if is_array {
                                    if let Some(len_expr) = names.array_len_exprs.get(&arr_name) {
                                        bound == len_expr
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        }
                    }
                    _ => false,
                };

                if bounds_eliminated {
                    // Direct raw read: no bounds check, no error trap.
                    // `o` is a zz_value; extract `.arr` for the raw C array.
                    let tmp = names.fresh("_idxv");
                    out.push_str(&format!(
                        "    zz_value {tmp} = zz_array_get_raw(({o}).arr, ({i}));\n"
                    ));
                    return tmp;
                }

                // String-index fast path: skip the `zz_index_get` tag
                // dispatch and call `zz_str_get` directly. `zz_str_get` has
                // an ASCII fast path that returns an interned 1-char
                // singleton (O(1), zero allocation), so a hot
                // `s[i] == " "` loop does no UTF-8 scan and no malloc per
                // index.
                let is_str_index = match obj.as_ref() {
                    Expr::Ident { name, .. } => names.lookup_type(name).is_some_and(|t| t == "Str"),
                    _ => false,
                };
                if is_str_index {
                    if let Expr::Ident { .. } = obj.as_ref() {
                        let otmp = names.fresh("_idxo");
                        let itmp = names.fresh("_idxi");
                        let err_tmp = names.fresh("_idxe");
                        let tmp = names.fresh("_idxv");
                        let i_boxed = self.box_index_arg(index, i, names);
                        out.push_str(&format!("    zz_value {otmp} = {o};\n"));
                        out.push_str(&format!("    zz_value {itmp} = {i_boxed};\n"));
                        out.push_str(&format!("    int {err_tmp} = 0;\n"));
                        out.push_str(&format!(
                            "    zz_value {tmp} = zz_str_get(({otmp}).s, {itmp}, &{err_tmp});\n"
                        ));
                        out.push_str(&format!(
                            "    if ({err_tmp}) {{ zz_index_trap({otmp}, {itmp}, \"{}\"); }}\n",
                            Self::c_escape(&names.current_scope.clone())
                        ));
                        return tmp;
                    }
                }

                // Box a scalar index (ident/raw-arith) to a zz_value.
                let i_boxed = self.box_index_arg(index, i, names);
                // Hoist the read into a temp and check the error flag:
                // OOB (and bad-receiver) reads trap instead of yielding
                // unit (VM parity). The SROA path above only fires for
                // statically in-bounds literals, so every dynamic read
                // flows through this check. Bound once into owned temps
                // (borrow-safe synchronous use) so the trap below reports
                // the exact operands without re-evaluating them (#251).
                let err_tmp = names.fresh("_idxe");
                let tmp = names.fresh("_idxv");
                let otmp = names.fresh("_idxo");
                let itmp = names.fresh("_idxi");
                let func = names.current_scope.clone();
                out.push_str(&format!("    zz_value {otmp} = {o};\n"));
                out.push_str(&format!(
                    "    zz_value {itmp} __attribute__((cleanup(zz_release))) = {i_boxed};\n"
                ));
                out.push_str(&format!("    int {err_tmp} = 0;\n"));
                out.push_str(&format!(
                    "    zz_value {tmp} = zz_index_get({otmp}, {itmp}, &{err_tmp});\n"
                ));
                out.push_str(&format!(
                    "    if ({err_tmp}) {{ zz_index_trap({otmp}, {itmp}, \"{}\"); }}\n",
                    Self::c_escape(&func)
                ));
                tmp
            }
            Expr::Slice {
                obj, start, end, ..
            } => {
                // `obj[a:b]` — array/string slicing. Missing bounds lower to
                // unit (the C runtime interprets unit as "from 0" / "to end").
                // Scalar bounds (int idents, raw arithmetic) must be boxed
                // like index args, or C rejects int64_t as zz_value.
                let o = self.emit_expr(obj, names, out);
                let s = match start {
                    Some(e) => {
                        let emitted = self.emit_expr(e, names, out);
                        self.box_index_arg(e, emitted, names)
                    }
                    None => "zz_unit()".to_string(),
                };
                let e = match end {
                    Some(e) => {
                        let emitted = self.emit_expr(e, names, out);
                        self.box_index_arg(e, emitted, names)
                    }
                    None => "zz_unit()".to_string(),
                };
                format!("zz_call_native3(zz_slice_value, {o}, {s}, {e})")
            }
            Expr::StructInit {
                name, fields, span, ..
            } => self.emit_struct_init(name, fields, *span, names, out),
            Expr::Field {
                obj, name, node_id, ..
            } => {
                // Phase 2: prefer the checker's recorded FieldIndex resolution
                // over re-deriving the field slot via type inference.
                if let Some(zz_checker::Resolution::FieldIndex { index, .. }) =
                    self.tp.resolution(*node_id).cloned()
                {
                    let raw = self.emit_field_index(obj, name, index, names, out);
                    return raw;
                }
                // SROA: if `obj` is a flat struct loop var (`p` in
                // `for p in pts { sum += p.x }`), rewrite `p.x` to
                // `({pts})[_idx].x` directly, eliminating the per-iteration
                // struct copy.
                if let Expr::Ident { name: obj_name, .. } = obj.as_ref() {
                    if let Some((arr_cid, idx_var, elem_ctype)) =
                        names.flat_struct_loop_vars.get(obj_name)
                    {
                        let idx_text = names.lookup(idx_var).unwrap_or(idx_var).to_string();
                        let field_ctype = self.field_type_from_struct(elem_ctype, name);
                        let raw = format!("({arr_cid})[{idx_text}].{name}");
                        return auto_box(&raw, field_ctype);
                    }
                }
                // Flat-array element field access: `arr[k].field` where `arr`
                // is a contiguous buffer of unboxed structs → direct
                // `({arr})[{k}].field`, no zz_index_get bounds-check/clone
                // and no zz_object_get_field strcmp. This is the struct_access
                // hot path. Handles both `arr[k].field` (Ident) and
                // `ns.arr[k].field` (Path for namespaced globals).
                if let Expr::Index {
                    obj: arr_obj,
                    index,
                    ..
                } = obj.as_ref()
                {
                    let (arr_name, sname) = match arr_obj.as_ref() {
                        zz_frontend::ast::Expr::Ident { name, .. } => {
                            let sname =
                                self.flat_array_from_ptr(names.lookup_type(name).unwrap_or(""));
                            (name.clone(), sname)
                        }
                        zz_frontend::ast::Expr::Path { parts, .. } if parts.len() == 2 => {
                            let joined = parts.join(".");
                            let sname =
                                self.flat_array_from_ptr(names.lookup_type(&joined).unwrap_or(""));
                            (joined, sname)
                        }
                        _ => (String::new(), None),
                    };
                    if sname.is_some() {
                        // Guard the C-id lookup: if the array has no registered
                        // C id, fall through to the boxed field-access path
                        // below instead of panicking.
                        if let Some(arr_cid) = names.lookup(&arr_name).map(str::to_string) {
                            let idx_raw = self.flat_index_expr(index, names, out);
                            // `sname` is the demangled/dotted ZZ name (e.g.
                            // `struct_array.Row`); `field_type_from_struct` needs
                            // the mangled C identifier (`struct_array_Row`) to
                            // match `tp.structs` keys.
                            let field_ctype = self.field_type_from_struct(
                                &format!("zz_struct_{}", mangle(sname.as_deref().unwrap_or(""))),
                                name,
                            );
                            let raw = format!("({arr_cid})[{idx_raw}].{name}");
                            return auto_box(&raw, field_ctype);
                        }
                    }
                }
                // Determine if the object is boxed (zz_value) or unboxed (C struct).
                // For unboxed: emit C struct field access (e.g., "obj.field").
                // For boxed: emit zz_object_get_field(&obj, "field").
                let obj_val = self.emit_expr(obj, names, out);
                // Try to determine if the object type is an unboxed struct.
                // Index receivers (`arr[i].field`) are always boxed
                // `zz_value`s at runtime — array elements (including DB
                // row dicts standing in for structs) never inhabit raw
                // C structs — so they must use the runtime accessor even
                // when the checker type is an unboxed struct. Call results
                // are also always boxed: every function returns `zz_value`
                // (struct returns are boxed via `emit_boxed_value`), so
                // `make_pt().x` and `id_pt(q).x` must use the runtime
                // accessor, never raw `(call).field`.
                let is_unboxed = if matches!(obj.as_ref(), Expr::Index { .. }) {
                    false
                } else if let Expr::Ident { name: obj_name, .. } = obj.as_ref() {
                    names
                        .lookup_type(obj_name)
                        .map(|t| t.starts_with("zz_struct_"))
                        .unwrap_or(false)
                } else if let Expr::StructInit { name: sname, .. } = obj.as_ref() {
                    // A struct literal of unboxed type lowers to a raw C
                    // struct value, so `Pt{...}.x` can use direct access.
                    self.is_unboxed_struct(sname)
                } else if matches!(
                    obj.as_ref(),
                    Expr::Field { .. } | Expr::Path { .. } | Expr::Paren { .. }
                ) {
                    // Field/Path chains lower raw only when rooted at a raw
                    // unboxed value (an unboxed local or literal). A chain
                    // rooted at a call/index (`make_pt().a.b`) is boxed at
                    // the first step, so every outer step stays boxed even
                    // though the checker type is still a struct.
                    let root_is_raw = {
                        let mut cur = obj.as_ref();
                        loop {
                            match cur {
                                Expr::Paren { expr, .. } => cur = expr.as_ref(),
                                Expr::Field { obj: inner, .. } => cur = inner.as_ref(),
                                Expr::Path { parts, .. } => {
                                    break parts
                                        .first()
                                        .and_then(|b| names.lookup_type(b))
                                        .map(|t| t.starts_with("zz_struct_"))
                                        .unwrap_or(false);
                                }
                                Expr::Ident { name: b, .. } => {
                                    break names
                                        .lookup_type(b)
                                        .map(|t| t.starts_with("zz_struct_"))
                                        .unwrap_or(false);
                                }
                                Expr::StructInit { name: s, .. } => {
                                    break self.is_unboxed_struct(s);
                                }
                                _ => break false,
                            }
                        }
                    };
                    if root_is_raw {
                        if let Some(zz_checker::Type::Struct(sname, _)) =
                            self.ty_at(names, obj.span())
                        {
                            self.is_unboxed_struct(sname)
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    // Calls, arrays, dicts, blocks, if/match, etc. all lower
                    // to boxed `zz_value` — never raw structs.
                    false
                };
                if is_unboxed {
                    // Unboxed struct: direct C field access, then auto-box
                    // scalar fields so the result is always a zz_value.
                    // Derive the field C type from the parent object's struct type.
                    let field_ctype = self.ty_at(names, obj.span()).and_then(|ot| {
                        if let zz_checker::Type::Struct(sname, _) = ot {
                            if let Some(sig) = self.tp.structs.get(sname) {
                                if let Some((_, ft)) = sig.fields.iter().find(|(n, _)| n == name) {
                                    return Some(self.type_to_c(ft));
                                }
                            }
                            // Promoted field through an embedded struct.
                            if let Some((chain, _)) =
                                self.resolve_access_chain(sname, std::slice::from_ref(name))
                            {
                                if let Some(leaf) = self.promoted_leaf_ctype(sname, &chain) {
                                    return Some(leaf);
                                }
                            }
                        }
                        None
                    });
                    // The raw access must follow the embedded chain when the
                    // field is promoted (`m().id` → `(tmp).Base.id`).
                    let raw = self
                        .ty_at(names, obj.span())
                        .and_then(|ot| match ot {
                            zz_checker::Type::Struct(sname, _) => self
                                .resolve_access_chain(sname, std::slice::from_ref(name))
                                .map(|(chain, _)| {
                                    let mut acc = format!("({obj_val})");
                                    for p in &chain {
                                        acc = format!("({acc}).{p}");
                                    }
                                    acc
                                }),
                            _ => None,
                        })
                        .unwrap_or_else(|| format!("({obj_val}).{name}"));
                    auto_box(&raw, field_ctype.as_deref())
                } else {
                    // Boxed object: use runtime function.
                    // `zz_object_get_field` takes a pointer, so we need
                    // an lvalue.  A simple Ident usually produces a C
                    // variable name (lvalue), but emission can also yield
                    // an rvalue for one (e.g. `zz_clone(v0)`) — so check
                    // the emitted form, not just the AST shape. Anything
                    // else (Index, Call, Field chain, …) is an rvalue —
                    // hoist to a temp.
                    //
                    // Prefer borrowing a plain Ident's C local directly:
                    // `zz_object_get_field` retains the field value it
                    // returns, so cloning the base just to take its
                    // address retains a share that is never released
                    // (~0.5KB/draw in struct loops, #188). The base
                    // outlives the read, so the borrow is sound.
                    if let Expr::Ident { name: base, .. } = obj.as_ref() {
                        if let Some(cid) = names.lookup(base).map(str::to_string) {
                            if is_simple_ident(&cid) {
                                return format!("zz_object_get_field(&{cid}, \"{name}\")");
                            }
                        }
                    }
                    if matches!(obj.as_ref(), Expr::Ident { .. }) && is_simple_ident(&obj_val) {
                        format!("zz_object_get_field(&{obj_val}, \"{name}\")")
                    } else {
                        let tmp = names.fresh("_field_obj");
                        out.push_str(&format!("    zz_value {tmp} = {obj_val};\n"));
                        format!("zz_object_get_field(&{tmp}, \"{name}\")")
                    }
                }
            }
            Expr::Array { elems, span, .. } => {
                // Fast path: stack-promote when the literal is provably
                // non-escaping AND every element is a scalar that lowers
                // to a raw C scalar expression. This eliminates both the
                // header bump-alloc and the per-iteration `realloc` of
                // the items buffer, achieving Rust-level throughput on
                // tight array-literal-in-loop benchmarks.
                if let Some(v) = self.try_emit_stack_array(elems, *span, names, out) {
                    return v;
                }
                // Fallback: arena-aware or heap-allocated construction.
                let arr_var = format!("__arr{}", names.counter);
                names.counter += 1;
                // Literal-literal path: pre-allocate the exact capacity —
                // `zz_array_new_lit` bump-allocates the header AND the items
                // buffer on the arena (or one heap block when escaping), so
                // element stores never realloc and never touch atomic
                // refcounts. Only applicable when every element lowers to a
                // plain scalar (int/float/bool): scalars carry no refcount,
                // so the clone-free direct store is perfectly safe.
                let mut scalar_inits: Vec<String> = Vec::with_capacity(elems.len());
                let mut all_scalar = true;
                for item in elems {
                    let mut scratch = String::new();
                    match self.emit_scalar_init(item, names, &mut scratch) {
                        Some(init) if scratch.is_empty() => scalar_inits.push(init),
                        _ => {
                            all_scalar = false;
                            break;
                        }
                    }
                }
                if all_scalar {
                    let arena_arg = match self.arena_for(*span) {
                        Some(arena) => format!("&{arena}"),
                        None => "NULL".to_string(),
                    };
                    out.push_str(&format!(
                        "    zz_value {arr_var} = zz_array_new_lit({arena_arg}, {});\n",
                        elems.len()
                    ));
                    for init in &scalar_inits {
                        // init = `{.tag=ZZ_INT, {.i=42}}`; reuse its innards
                        // inside the compound-literal wrapper.
                        let inner = &init[1..init.len() - 1];
                        out.push_str(&format!(
                            "    zz_array_push_lit({arr_var}.arr, (zz_value){{{inner}}});\n"
                        ));
                    }
                    return arr_var;
                }
                // Non-scalar fallback: force arena allocation inside a loop body with
                // an arena reset or for a provably non-escaping literal. This
                // is safe because the per-iteration reset frees the object
                // before any function call could observe it. Function calls
                // that receive arena-allocated objects must not retain them.
                let ctor = match self.arena_for(*span) {
                    Some(arena) => format!("zz_array_new_arena_sized(&{arena}, {})", elems.len()),
                    None => "zz_array_new()".to_string(),
                };
                out.push_str(&format!("    zz_value {arr_var} = {ctor};\n"));
                for item in elems {
                    self.append_container_item(&arr_var, item, names, out);
                }
                arr_var
            }
            Expr::Tuple { items, .. } => {
                // Tuples are represented as arrays. The empty tuple `()` lowers
                // to an empty array so `stringify(())` is `[]` (matches VM).
                let arr_var = names.fresh("__tup");
                let ctor = if items.is_empty() {
                    "zz_array_new()".to_string()
                } else {
                    match self.arena_for(zz_frontend::span::Span::new(0, 0)) {
                        Some(arena) => {
                            format!("zz_array_new_arena_sized(&{arena}, {})", items.len())
                        }
                        None => "zz_array_new()".to_string(),
                    }
                };
                out.push_str(&format!("    zz_value {arr_var} = {ctor};\n"));
                if !items.is_empty() {
                    for item in items {
                        self.append_container_item(&arr_var, item, names, out);
                    }
                }
                arr_var
            }
            Expr::Dict { entries, span, .. } => {
                // Stack-promoted dict literal: header and entries both live
                // on the C stack, released in O(1) at frame exit. Falls
                // through to the arena/heap path when the dict escapes or
                // has non-scalar keys/values.
                if let Some(v) = self.try_emit_stack_dict(entries, *span, names, out) {
                    return v;
                }
                // Create a temp to hold the dict, populate entries, return the temp.
                let dv = names.fresh("__dict");
                let n = entries.len();
                let arena_code = match self.arena_for(*span) {
                    Some(arena) => format!("zz_dict_new_arena_sized(&{arena}, {n})"),
                    // Heap path is also pre-sized: avoids the calloc +
                    // realloc cascade when the literal escapes the arena.
                    None => format!("zz_dict_new_sized({n})"),
                };
                out.push_str(&format!("    zz_value {dv} = {arena_code};\n"));

                // Fast path: arena-allocated dict with string-literal keys.
                // Write entries directly into the entries buffer, bypassing
                // `zz_index_set` (which pays hash probe + clone + heal per
                // insert). Safe because the dict is fresh (no aliasing),
                // keys are interned string literals (no clone needed), and
                // values are scalars (no heal needed). The arena reset will
                // free everything when the loop iteration ends.
                let all_str_keys = entries.iter().all(|(k, _)| matches!(k, Expr::Str { .. }));
                if self.arena_for(*span).is_some() && all_str_keys {
                    for (i, (k, v)) in entries.iter().enumerate() {
                        let Expr::Str { value, .. } = k else {
                            unreachable!()
                        };
                        let raw_val = self.emit_expr(v, names, out);
                        let val = box_scalar_operand(v, names, &raw_val);
                        let escaped = Self::c_escape(value);
                        out.push_str(&format!(
                            "    {dv}.dict->entries[{i}].key = zz_str_static(\"{escaped}\");\n    {dv}.dict->entries[{i}].val = {val};\n    {dv}.dict->len = {};\n",
                            i + 1
                        ));
                    }
                } else {
                    let arena = self.arena_for(*span).is_some();
                    for (k, v) in entries {
                        let raw_key = self.emit_expr(k, names, out);
                        let raw_val = self.emit_expr(v, names, out);
                        // Box raw-scalar keys/values (loop vars, arithmetic)
                        // so every insert argument is a real zz_value.
                        let key = box_scalar_operand(k, names, &raw_key);
                        let val = box_scalar_operand(v, names, &raw_val);
                        if arena {
                            // Fresh arena literal: pre-sized (cap == n) and
                            // uniquely owned, so skip zz_index_set's `refs !=
                            // 1` heap-dup — which would copy an arena dict to
                            // heap on every literal evaluation inside a loop
                            // (the B4 target). Insert directly with zz_dict_set,
                            // then release the caller's share of the value
                            // (mirrors zz_index_set's dict arm, which releases
                            // its local `item` copy). Keys are cloned by
                            // zz_dict_set, so the caller keeps its key share.
                            let val_tmp = names.fresh("_dv");
                            out.push_str(&format!(
                                "    zz_value {val_tmp} = {val};\n    zz_dict_set({dv}.dict, {key}, {val_tmp});\n    zz_release(&{val_tmp});\n"
                            ));
                        } else {
                            out.push_str(&format!(
                                "    {{ int _de = 0; zz_index_set(&{dv}, {key}, {val}, &_de); }}\n"
                            ));
                        }
                    }
                }
                dv
            }
            #[allow(unreachable_patterns)]
            Expr::Fmt { parts, .. } => {
                // Format string: build by concatenating parts as strings.
                if parts.is_empty() {
                    return "zz_str_static(\"\")".to_string();
                }
                let fvar = format!("__fmt{}", names.counter);
                names.counter += 1;
                out.push_str(&format!("    zz_value {fvar} __attribute__((cleanup(zz_release))) = zz_str_static(\"\");\n"));
                for part in parts {
                    match part {
                        zz_frontend::ast::FmtPart::Text(value) => {
                            let lit = Self::emit_str_literal_plain(value);
                            out.push_str(&format!("    {{ zz_value _r __attribute__((cleanup(zz_release))) = zz_to_str({lit}, &(int){{0}}); zz_release(&{fvar}); {fvar} = zz_binop_cat({fvar}, _r); }}\n"));
                        }
                        zz_frontend::ast::FmtPart::Expr(expr, spec) => {
                            let val = self.emit_expr(expr, names, out);
                            // Box scalar interpolated values so `zz_to_str`/
                            // `zz_to_str_fmt` receive a `zz_value`. Function
                            // calls returning bool/int/float lower to raw
                            // scalar statement expressions, which are not
                            // valid `zz_value` arguments.
                            let val = box_scalar_operand(expr, names, &val);
                            // Unboxed structs render through their generated
                            // `debug_string`. (`zz_to_str` needs a `zz_value`.)
                            let val = if spec.is_none() {
                                if let Some(sname) = self.unboxed_struct_of_expr(expr, names) {
                                    self.stringify_struct_value(&sname, val, names, out)
                                } else {
                                    val
                                }
                            } else {
                                val
                            };
                            if let Some(ref s) = spec {
                                let spec_str = format!("\"{}\"", Self::c_escape(s));
                                out.push_str(&format!("    {{ zz_value _r __attribute__((cleanup(zz_release))) = zz_str_owned(zz_to_str_fmt({val}, {spec_str})); zz_release(&{fvar}); {fvar} = zz_binop_cat({fvar}, _r); }}\n"));
                            } else {
                                out.push_str(&format!("    {{ zz_value _r __attribute__((cleanup(zz_release))) = zz_to_str({val}, &(int){{0}}); zz_release(&{fvar}); {fvar} = zz_binop_cat({fvar}, _r); }}\n"));
                            }
                        }
                    }
                }
                fvar
            }
            Expr::Variant {
                name, arg, span, ..
            } => {
                // `.ok(x)`, `.err(e)`, `.some(x)`, `.none`
                // Payloads arrive as `zz_value`: box raw-scalar args
                // (unboxed int/float/bool locals, literals, scalar
                // arithmetic) so `zz_variant_ok(v1)` never receives a
                // bare `int64_t`.
                // A scalar payload on a provably non-escaping variant uses
                // the arena box (bump-alloc, no per-box malloc/free) instead
                // of the heap box; everything else keeps the heap path.
                let arena = self.arena_for(*span);
                let ctor = |heap: &str, ar: &str, boxed: &str| -> String {
                    match &arena {
                        Some(a) => format!("{ar}({boxed}, &{a})"),
                        None => format!("{heap}({boxed})"),
                    }
                };
                let scalar_payload =
                    |a: &Expr, names: &NameCtx| scalar_operand_type(a, names).is_some();
                match name.as_str() {
                    "some" => {
                        if let Some(a) = arg {
                            let inner = self.emit_expr(a, names, out);
                            let boxed = box_scalar_operand(a, names, &inner);
                            if scalar_payload(a, names) {
                                ctor("zz_variant_some", "zz_variant_some_arena", &boxed)
                            } else {
                                format!("zz_variant_some({boxed})")
                            }
                        } else {
                            "(zz_value){ZZ_OPTION_NONE, {0}}".to_string()
                        }
                    }
                    "none" => "(zz_value){ZZ_OPTION_NONE, {0}}".to_string(),
                    "ok" => {
                        if let Some(a) = arg {
                            let inner = self.emit_expr(a, names, out);
                            let boxed = box_scalar_operand(a, names, &inner);
                            if scalar_payload(a, names) {
                                ctor("zz_variant_ok", "zz_variant_ok_arena", &boxed)
                            } else {
                                format!("zz_variant_ok({boxed})")
                            }
                        } else {
                            "(zz_value){ZZ_RESULT_OK, {0}}".to_string()
                        }
                    }
                    "err" => {
                        if let Some(a) = arg {
                            let inner = self.emit_expr(a, names, out);
                            let boxed = box_scalar_operand(a, names, &inner);
                            if scalar_payload(a, names) {
                                ctor("zz_variant_err", "zz_variant_err_arena", &boxed)
                            } else {
                                format!("zz_variant_err({boxed})")
                            }
                        } else {
                            "(zz_value){ZZ_RESULT_ERR, {0}}".to_string()
                        }
                    }
                    _ => "zz_unit()".to_string(),
                }
            }
            Expr::IfLet {
                pat,
                value,
                then,
                els,
                ..
            } => {
                // Desugar `if let pat = val { body } else { alt }`
                // into `match val { pat => body, _ => alt }`
                let wildcard_body = match els {
                    Some(e) => (**e).clone(),
                    None => Expr::Bool {
                        value: false,
                        span: zz_frontend::span::Span::default(),
                        node_id: zz_frontend::ast::NodeId::default(),
                    },
                };
                let arms = vec![
                    MatchArm {
                        pat: pat.clone(),
                        guard: None,
                        body: Expr::Block(then.clone()),
                        span: zz_frontend::span::Span::default(),
                        node_id: zz_frontend::ast::NodeId::default(),
                    },
                    MatchArm {
                        pat: Pattern::Wildcard {
                            span: zz_frontend::span::Span::default(),
                            node_id: zz_frontend::ast::NodeId::default(),
                        },
                        guard: None,
                        body: wildcard_body,
                        span: zz_frontend::span::Span::default(),
                        node_id: zz_frontend::ast::NodeId::default(),
                    },
                ];
                self.emit_match(value, &arms, names, out)
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                let result = self.emit_match(scrutinee, arms, names, out);
                // Branch-join soundness (mirrors the if-statement firewall
                // at stmt.rs:4022): a variable may have been reassigned in a
                // match arm, so literal-length knowledge is stale at the
                // join point.
                names.clear_array_lens();
                result
            }
            Expr::ListComp {
                body,
                var,
                iter,
                filter,
                ..
            } => {
                let comp = names.fresh("__comp");
                // Consume the one-shot flat-storage permission (set by a
                // `Decl` that will adopt the buffer). Nested comprehensions
                // inside this one's body must stay boxed.
                let allow_flat = self.flat_comp_ok.replace(false);
                // Static bounds when the iterable is `range(a, b)` or `a..b`.
                let bounds: Option<(String, String)> = match iter.as_ref() {
                    Expr::Call { callee, args, .. } => {
                        let is_range = matches!(
                            callee.as_ref(),
                            Expr::Ident { name, .. } if name == "range"
                        );
                        if is_range {
                            match args.len() {
                                // range(stop) == 0..stop, matching `emit_for`
                                // and the runtime `range` native.
                                1 => {
                                    let b = self.emit_expr(&args[0], names, out);
                                    let b = box_scalar_operand(&args[0], names, &b);
                                    Some(("zz_int(0)".to_string(), b))
                                }
                                // range(start, stop)
                                2 => {
                                    let a = self.emit_expr(&args[0], names, out);
                                    let a = box_scalar_operand(&args[0], names, &a);
                                    let b = self.emit_expr(&args[1], names, out);
                                    let b = box_scalar_operand(&args[1], names, &b);
                                    Some((a, b))
                                }
                                _ => None,
                            }
                        } else {
                            None
                        }
                    }
                    Expr::Range { start, end, .. } => {
                        let a = self.emit_expr(start, names, out);
                        let a = box_scalar_operand(start, names, &a);
                        let b = self.emit_expr(end, names, out);
                        let b = box_scalar_operand(end, names, &b);
                        Some((a, b))
                    }
                    _ => None,
                };

                // Fast path: scalar body + known bounds + no filter → flat
                // storage. `[true for _ in 0..n]` becomes `bool *buf =
                // alloc(n); for (...) buf[len++] = true;` — raw memory
                // access with zero boxed-value overhead.
                let is_scalar_body = matches!(
                    body.as_ref(),
                    Expr::Bool { .. } | Expr::Int { .. } | Expr::Float { .. }
                );
                if is_scalar_body && filter.is_none() && !self.green_active() && allow_flat {
                    if let Some((ref a, ref b)) = bounds {
                        let (elem_ctype, raw_val): (&str, String) = match body.as_ref() {
                            Expr::Bool { value, .. } => (
                                "bool",
                                if *value {
                                    "true".to_string()
                                } else {
                                    "false".to_string()
                                },
                            ),
                            Expr::Int { value, .. } => ("int64_t", value.to_string()),
                            Expr::Float { value, .. } => ("double", value.to_string()),
                            _ => unreachable!(),
                        };
                        // Hoist loop bounds once — used for both arena alloc size
                        // and fill loop, avoiding duplicate zz_int() calls.
                        let ha = names.fresh("__a");
                        let hb = names.fresh("__b");
                        out.push_str(&format!(
                            "    int64_t {ha} = ({a}).i; int64_t {hb} = ({b}).i;\n"
                        ));
                        // Declare flat buffer on the function arena (O(1) reset at
                        // function exit, no per-element refcount traffic).
                        out.push_str(&format!(
                            "    {elem_ctype} *{comp} = ({elem_ctype} *)zz_arena_alloc(&_func_arena, (size_t)({hb} - {ha}) * sizeof({elem_ctype}), 1);\n"
                        ));
                        out.push_str(&format!("    size_t {comp}_len = 0;\n"));
                        out.push_str(&format!("    size_t {comp}_cap = ({hb} - {ha});\n"));
                        // Record flat backing so `flat_index_receiver` and index
                        // stores emit direct `comp[i]` access.
                        names
                            .flat_backing
                            .insert(comp.clone(), (comp.clone(), elem_ctype.to_string()));
                        // Strip zz_int()/zz_float()/zz_bool() wrapper so the
                        // stored length matches raw loop bounds (e.g. "n" not
                        // "zz_int(n)") for bounds-check elimination.
                        let b_raw = ["zz_int(", "zz_float(", "zz_bool("]
                            .iter()
                            .find_map(|p| b.strip_prefix(p).and_then(|s| s.strip_suffix(')')))
                            .unwrap_or(b.as_str());
                        names
                            .array_len_exprs
                            .insert(comp.clone(), b_raw.to_string());
                        // Emit the fill loop using hoisted bounds __a/__b.
                        out.push_str(&format!(
                            "    for (int64_t __ci = {ha}; __ci < {hb}; __ci++) {{\n"
                        ));
                        names.push_scope();
                        let xcid = names.enter(&var.name);
                        out.push_str(&format!("        zz_value {xcid} = zz_int(__ci);\n"));
                        out.push_str(&format!("        {comp}[{comp}_len++] = {raw_val};\n"));
                        names.pop_scope();
                        out.push_str("    }\n");
                        // Set last_flat_comp AFTER the loop's pop_scope clears it.
                        names.last_flat_comp = Some((comp.clone(), elem_ctype.to_string()));
                        return comp;
                    }
                }

                // Boxed path: existing behavior.
                out.push_str(&format!("    zz_value {comp} = zz_array_new();\n"));
                // Pre-reserve capacity for counted comprehensions:
                // `[x for _ in 0..n]` pre-sizes the result to n elements,
                // eliminating per-iteration grow guards during construction.
                if let Some((ref a, ref b)) = bounds {
                    // Hoist loop bounds once — used for both reserve and fill
                    // loop, avoiding duplicate zz_int() calls.
                    let ha = names.fresh("__a");
                    let hb = names.fresh("__b");
                    out.push_str(&format!(
                        "    int64_t {ha} = ({a}).i; int64_t {hb} = ({b}).i;\n"
                    ));
                    out.push_str(&format!(
                        "    {{ int _e = 0; zz_array_reserve({comp}, (size_t)({hb} - {ha}), &_e); }}\n"
                    ));
                    out.push_str(&format!(
                        "    for (int64_t __ci = {ha}; __ci < {hb}; __ci++) {{\n"
                    ));
                    // Track comprehension array length for bounds-check elimination:
                    // `[x for _ in 0..n]` creates an array of length `n`, so
                    // `arr[i]` with `i < n` inside a subsequent loop is in bounds.
                    names.array_len_exprs.insert(comp.clone(), b.clone());
                    // Lexical scope for the comprehension variable
                    // (shadowing must not leak past the braces).
                    names.push_scope();
                    let xcid = names.enter(&var.name);
                    out.push_str(&format!("        zz_value {xcid} = zz_int(__ci);\n"));
                    let mut body_scratch = String::new();
                    // `zz_vec_append` below retains the element.
                    self.fmt_borrow.set(true);
                    let bv = self.emit_expr(body, names, &mut body_scratch);
                    let bv = box_scalar_operand(body, names, &bv);
                    if let Some(c) = filter {
                        let mut cond_scratch = String::new();
                        let cv = self.emit_expr(c, names, &mut cond_scratch);
                        let cv = box_scalar_operand(c, names, &cv);
                        // Flat bool array reads emit a raw C bool — use directly
                        // without zz_truthy().
                        if cv.starts_with("zz_") {
                            out.push_str(&format!("        if (zz_truthy({cv})) {{\n"));
                        } else {
                            out.push_str(&format!("        if ({cv}) {{\n"));
                        }
                        out.push_str(&cond_scratch);
                        out.push_str(&body_scratch);
                        out.push_str(&format!(
                            "            {{ int _e = 0; zz_vec_append({comp}, {bv}, &_e); }}\n"
                        ));
                        out.push_str("        }\n");
                    } else {
                        out.push_str(&body_scratch);
                        out.push_str(&format!(
                            "        {{ int _e = 0; zz_vec_append({comp}, {bv}, &_e); }}\n"
                        ));
                    }
                    out.push_str("    }\n");
                    names.pop_scope();
                } else {
                    out.push_str("    // unsupported comprehension iterable\n");
                }
                comp
            }
            Expr::Break { .. } => {
                out.push_str("    break;\n");
                "zz_unit()".to_string()
            }
            Expr::Continue { .. } => {
                out.push_str("    continue;\n");
                "zz_unit()".to_string()
            }
            Expr::Closure { params, body, .. } => {
                let (fname, cap_arr, kind_arr, size_arr, n, green) =
                    self.emit_closure_parts(params, body, names, out, false);
                if n == 0 {
                    if green {
                        format!("zz_closure_make_green({fname})")
                    } else {
                        format!("zz_closure_make({fname})")
                    }
                } else {
                    format!(
                        "zz_closure_make_ex_typed{green}({fname}, {cap_arr}, {kind_arr}, {size_arr}, {n})",
                        green = if green { "_green" } else { "" },
                    )
                }
            }
            Expr::Try {
                expr: inner, span, ..
            } => self.emit_try(inner, *span, names, out),
        }
    }

    /// Lower a closure literal's body definition + capture arrays, returning
    /// the pieces a construction call needs:
    /// (fn name, cap array, kind array, size array, ncaps, green).
    /// Array exprs are `"NULL"` when the closure captures nothing (no arrays
    /// emitted). Shared by the general `make` path and the `task.spawn`
    /// fast path (`zz_spawn_ex`, which skips the intermediate rep).
    /// `spawn_snapshot` is true only for the `task.spawn` closure-literal
    /// fast path: globals referenced in the body are snapshotted into the
    /// worker environment by value at spawn time (heap cells initialized
    /// from `zz_clone`/`zz_int`/... of the global), matching the VM's
    /// freeze semantics. General closure literals pass `false` and keep
    /// today's by-reference capture semantics for locals (and direct
    /// global access).
    pub(crate) fn emit_closure_parts(
        &self,
        params: &[Param],
        body: &Expr,
        names: &mut NameCtx,
        out: &mut String,
        spawn_snapshot: bool,
    ) -> (String, String, String, String, usize, bool) {
        // Allocate the id up front (not from `closure_defs.len()`):
        // lowering the body re-enters closure lowering for nested literals
        // while no borrow is held, so ids stay unique.
        let cid = {
            let n = self.closure_seq.get();
            self.closure_seq.set(n + 1);
            n
        };
        // Free variables bound outside the closure become shared
        // heap cells in the environment (match VM by-reference
        // capture). Names resolving to nothing here (plain function
        // names, namespaces) are skipped.
        let param_names: Vec<String> = params.iter().map(|p| p.name.name.clone()).collect();
        let mut caps: Vec<(String, String, String, Option<zz_checker::Type>)> = Vec::new();
        for fv in zz_hir::closure_free_vars(&param_names, body, &self.global_set) {
            // A captured name may be mutated through the shared cell
            // after this point: drop index forwarding for it (plus any
            // literal mentioning it) so later reads stay truthful.
            names.invalidate_stack_array_elems(&fv);
            let ptr = match names.cell_ptr(&fv) {
                Some(p) => p,
                None => {
                    // Promote stack variables (e.g. top-level loop vars) to
                    // heap cells so closures can capture them by reference
                    // (#532). Without this, a closure inside a top-level
                    // `for` loop reads the loop variable as an uninitialized
                    // global instead of the per-iteration value.
                    let stack_ctype = names
                        .stack
                        .get(&fv)
                        .and_then(|v| v.last())
                        .map(|(_, c)| c.clone());
                    match stack_ctype {
                        Some(ctype) => {
                            let ptr = names.fresh("_capcell");
                            let deref = format!("(*{ptr})");
                            names.insert_capture(&fv, &ptr, &deref, &ctype, None);
                            caps.push((fv, ptr.clone(), ctype.clone(), None));
                            // Emit the cell variable declaration so the cap
                            // array can reference it.
                            out.push_str(&format!(
                                "    {ctype} *{ptr} = ({ctype}*)malloc(sizeof({ctype}));\n"
                            ));
                            continue;
                        }
                        None => continue,
                    }
                }
            };
            let ctype = names.lookup_type(&fv).unwrap_or("zz_value").to_string();
            let checker = names.checker_types.get(&fv).cloned();
            caps.push((fv, ptr, ctype, checker));
        }
        // `task.spawn` snapshot: module-level globals referenced in the
        // worker body are copied by value into per-spawn heap cells at
        // spawn time, matching the VM's freeze semantics. The cell is
        // registered as a capture so the closure body reads/writes it via
        // `env[i]`; the outer `names` is NOT polluted, so references to
        // the same global after the spawn (in the enclosing function)
        // still resolve to the live global.
        if spawn_snapshot {
            for g in zz_hir::globals_used_in_expr(&param_names, body, &self.global_set) {
                let (cid, ctype) = self
                    .global_list
                    .iter()
                    .find(|(n, _, _, _)| n == &g)
                    .map(|(_, cid, ctype, _)| (cid.clone(), ctype.clone()))
                    .unwrap_or_else(|| (g.clone(), "zz_value".to_string()));
                let ptr = names.fresh("_capcell");
                // Box the global into a `zz_value` snapshot cell. The
                // worker gets its own refcounted share, so mutating it
                // never disturbs the spawner's global.
                let init = match ctype.as_str() {
                    "zz_value" => format!("zz_clone({cid})"),
                    "int64_t" => format!("zz_int({cid})"),
                    "double" => format!("zz_double({cid})"),
                    "bool" => format!("zz_bool({cid})"),
                    _ => format!("zz_clone({cid})"),
                };
                out.push_str(&format!(
                    "    zz_value *{ptr} = (zz_value*)malloc(sizeof(zz_value));\n    *{ptr} = {init};\n"
                ));
                caps.push((g.clone(), ptr.clone(), "zz_value".to_string(), None));
                // NOTE: deliberately NOT `insert_capture`d into the outer
                // `names`, so references to the same global after the spawn
                // (in the enclosing function) still resolve to the live
                // global. The closure body re-registers it as `env[i]` in
                // its own names via `emit_closure_inner`.
            }
        }
        let body_c = self.emit_closure(params, body, cid, &caps, names, out);
        self.closure_defs.borrow_mut().push(body_c);
        // Emit a forward declaration so the closure is visible to
        // call sites that appear before the closure definition.
        self.closure_forward_decls.borrow_mut().push(format!(
            "{} zz_value zz_closure_{cid}(zz_value *args, size_t argc, void **env, size_t nenv);\n",
            self.link_kw()
        ));
        // Green closures (B3 suspendable frames): eligible bodies
        // lower to a state machine and suspend instead of parking.
        let green = super::green::closure_green_eligible(self, body);
        let fname = format!("zz_closure_{cid}");
        if caps.is_empty() {
            (
                fname,
                "NULL".to_string(),
                "NULL".to_string(),
                "NULL".to_string(),
                0,
                green,
            )
        } else {
            let cap_arr = names.fresh("_cap");
            let ptrs: Vec<String> = caps.iter().map(|(_, p, _, _)| p.clone()).collect();
            out.push_str(&format!(
                "    void *{cap_arr}[] = {{{}}};\n",
                ptrs.join(", ")
            ));
            // Cell layout for the rep: boxed `zz_value` cells
            // deep-copy on spawn; anything else (unboxed int /
            // double / bool / struct cells) copies byte-wise.
            // `zz_value_dup` reads this — without it every cell
            // is misread as `zz_value*` (spawn segfault class).
            let kind_arr = names.fresh("_capkind");
            let kinds: Vec<String> = caps
                .iter()
                .map(|(_, _, ctype, _)| if ctype == "zz_value" { "0" } else { "1" }.to_string())
                .collect();
            out.push_str(&format!(
                "    unsigned char {kind_arr}[] = {{{}}};\n",
                kinds.join(", ")
            ));
            let size_arr = names.fresh("_capsz");
            let sizes: Vec<String> = caps
                .iter()
                .map(|(_, _, ctype, _)| format!("sizeof({ctype})"))
                .collect();
            out.push_str(&format!(
                "    size_t {size_arr}[] = {{{}}};\n",
                sizes.join(", ")
            ));
            (fname, cap_arr, kind_arr, size_arr, caps.len(), green)
        }
    }

    /// Emit a C static function for a closure literal `|p1, p2| body` and
    /// return the closure's C body text. Param values arrive boxed in `args[]`;
    /// captured variables arrive as shared cells in `env[]` (see the creation
    /// site, which passes the same `caps` layout). The body expression is
    /// lowered against params + captures and returned.
    pub(crate) fn emit_closure(
        &self,
        params: &[Param],
        body: &Expr,
        cid: usize,
        caps: &[(String, String, String, Option<zz_checker::Type>)],
        outer_names: &mut NameCtx,
        _out: &mut String,
    ) -> String {
        // Green transform (B3): suspendable bodies lower every local to a
        // task-frame cell and split at blocking calls into resume labels.
        let green = super::green::closure_green_eligible(self, body);
        if green {
            self.green.borrow_mut().replace(GreenCtx::new());
        }
        // Loop arenas cannot survive a suspend (stack buffers): force heap
        // allocation throughout green bodies. Save/restore the outer state
        // (closures may be created inside outer loop bodies).
        let saved_arena = self.current_loop_arena.borrow().clone();
        if green {
            *self.current_loop_arena.borrow_mut() = None;
        }
        // Closures are always boxed (`zz_closure_N` returns `zz_value`),
        // even when nested inside a `_u` body: suspend the unboxed-return
        // flag across the inner lowering so tail returns stay boxed.
        let saved_unboxed = *self.unboxed_ret.borrow();
        *self.unboxed_ret.borrow_mut() = None;
        let scope = outer_names.current_scope.clone();
        let mut o = self.emit_closure_inner(params, body, cid, caps, green, &scope);
        *self.unboxed_ret.borrow_mut() = saved_unboxed;
        if green {
            self.green_finish(&mut o);
            *self.current_loop_arena.borrow_mut() = saved_arena;
        }
        o
    }

    fn emit_closure_inner(
        &self,
        params: &[Param],
        body: &Expr,
        cid: usize,
        caps: &[(String, String, String, Option<zz_checker::Type>)],
        green: bool,
        scope: &str,
    ) -> String {
        let mut names = NameCtx::new();
        // Closure bodies check under the enclosing function: inherit its
        // scope so typed lookups hit the right entries.
        names.current_scope = scope.to_string();
        self.seed_globals(&mut names);
        self.seed_scalar_fns(&mut names);
        for (i, (name, _, ctype, checker)) in caps.iter().enumerate() {
            let ptr = format!("env[{i}]");
            let deref = NameCtx::cap_deref_of(&ptr, ctype);
            names.insert_capture(name, &ptr, &deref, ctype, checker.clone());
        }
        // Bindings of THIS body captured by a deeper closure literal.
        {
            let param_names: Vec<String> = params.iter().map(|p| p.name.name.clone()).collect();
            names.capture_set = self.expr_capture_set(&param_names, body);
        }
        let mut o = String::new();
        o.push_str(&format!(
            "{} zz_value zz_closure_{cid}(zz_value *args, size_t argc, void **env, size_t nenv) {{\n",
            self.link_kw()
        ));
        o.push_str("    (void)argc;\n");
        o.push_str("    (void)nenv;\n");
        if caps.is_empty() {
            o.push_str("    (void)env;\n");
        }
        // Non-green closures get a per-invocation bump arena: NonEscaping
        // allocations in the closure body are bump-allocated here and
        // reclaimed in O(1) at every return path. Green closures always
        // heap-allocate (stack arenas cannot survive a suspend).
        if !green {
            o.push_str("    zz_arena _func_arena __attribute__((cleanup(zz_arena_destroy)));\n");
            o.push_str("    zz_arena_init(&_func_arena, 65536);\n");
        }
        if green {
            // Suspendable prologue: fetch the task frame (trampoline-set)
            // or stand up a stack-backed sync frame (sync calls: NULL
            // TLS). The cleanup attribute frees sync cell contents at
            // every exit; task frames are freed by the trampoline on
            // completion and survive suspend-returns. `_gcell` pointers
            // restore from frame slots (a resume jumps over their
            // allocation sites), then resume dispatches to the yield
            // label. Placeholders expand in `green_finish`.
            o.push_str("    zz_task_frame *zz_fr = zz_green_frame();\n");
            o.push_str(
                "    __attribute__((cleanup(zz_sync_frame_cleanup))) zz_task_frame zz_sync_fr;\n",
            );
            o.push_str("    void *_sync_cells[/*GREEN_NSLOTS*/];\n");
            o.push_str("    unsigned char _sync_kind[/*GREEN_NSLOTS*/];\n");
            o.push_str("    size_t _sync_size[/*GREEN_NSLOTS*/];\n");
            o.push_str("    zz_task_frame_init(&zz_sync_fr);\n");
            o.push_str("    if (!zz_fr) {\n");
            o.push_str("        memset(_sync_cells, 0, sizeof(_sync_cells));\n");
            o.push_str("        memset(_sync_kind, 0, sizeof(_sync_kind));\n");
            o.push_str("        memset(_sync_size, 0, sizeof(_sync_size));\n");
            o.push_str("        zz_sync_fr.cells = _sync_cells;\n");
            o.push_str("        zz_sync_fr.cell_kind = _sync_kind;\n");
            o.push_str("        zz_sync_fr.cell_size = _sync_size;\n");
            o.push_str("        zz_sync_fr.ncells = /*GREEN_NSLOTS*/;\n");
            o.push_str("        zz_fr = &zz_sync_fr;\n");
            o.push_str("    }\n");
            o.push_str("    if (!zz_fr->cells) {\n");
            o.push_str("        zz_fr->cells = (void**)calloc(/*GREEN_NSLOTS*/, sizeof(void*));\n");
            o.push_str("        zz_fr->cell_kind = (unsigned char*)calloc(/*GREEN_NSLOTS*/, 1);\n");
            o.push_str(
                "        zz_fr->cell_size = (size_t*)calloc(/*GREEN_NSLOTS*/, sizeof(size_t));\n",
            );
            o.push_str("        if (!zz_fr->cells || !zz_fr->cell_kind || !zz_fr->cell_size) { fprintf(stderr, \"zz: out of memory (frame cells)\\n\"); exit(1); }\n");
            o.push_str("        zz_fr->ncells = /*GREEN_NSLOTS*/;\n");
            o.push_str("        zz_fr->owns_cells = 1;\n");
            o.push_str("    }\n");
            o.push_str("/*GREEN_DECLS*/");
            o.push_str("/*GREEN_RESTORE*/");
            o.push_str("    if (zz_fr->resume != 0) {\n");
            o.push_str("        switch (zz_fr->resume) {\n");
            o.push_str("/*GREEN_DISPATCH*/");
            o.push_str("        default: break;\n");
            o.push_str("        }\n");
            o.push_str("        return zz_unit();\n");
            o.push_str("    }\n");
        } else {
            // No function arena: nothing lowers allocations into it
            // (loop bodies use their own sub-arenas, everything else is
            // heap). A per-call 64KB init here used to leak on every
            // closure invocation (epilogue unreachable past `return`).
        }
        o.push_str("    int __defers[32];\n");
        o.push_str("    int __defer_n = 0;\n");
        for (i, p) in params.iter().enumerate() {
            if green {
                // Params must survive a suspend: frame cells, assigned
                // from the re-passed `args[]` on first entry (resume
                // skips straight to the yield label).
                let (ptr, deref, n) = self.green_cell(&mut names, "zz_value", true, &mut o, None);
                o.push_str(&format!("    {deref} = args[{i}];\n"));
                names.enter_cell(&p.name.name, &ptr, &deref, "zz_value", n);
                continue;
            }
            if names.capture_set.contains(&p.name.name) {
                // Captured param: heap cell shared with nested closures.
                let n = names.bump_counter();
                let ptr = format!("_cell{n}");
                let deref = NameCtx::owner_deref(&ptr);
                o.push_str(&format!(
                    "    zz_value *{ptr} = (zz_value*)malloc(sizeof(zz_value));\n"
                ));
                o.push_str(&format!("    {deref} = args[{i}];\n"));
                names.enter_cell(&p.name.name, &ptr, &deref, "zz_value", n);
            } else {
                let cid_enter = names.enter(&p.name.name);
                o.push_str(&format!("    zz_value {cid_enter} = args[{i}];\n"));
            }
        }
        let mut body_out = String::new();
        // Block bodies use function-style tail handling so a trailing value
        // expression (e.g. `{ count = count + d; count }`) becomes the return
        // value instead of unit. Bare-expression bodies evaluate inline.
        let block_body: Option<zz_frontend::ast::Block> = match body {
            Expr::Block(b) => Some(b.clone()),
            _ => None,
        };
        let val = match &block_body {
            Some(b) => {
                self.emit_func_block(b, &mut names, &mut body_out, true);
                o.push_str(&body_out);
                // Defer runner lands before the tail returns below.
                String::new()
            }
            None => {
                // A bare body that IS a suspendable call (`|_| recv(c)`)
                // is a statement-level yield: suspend instead of parking.
                if green {
                    self.stmt_direct.set(true);
                }
                let v = self.emit_expr(body, &mut names, &mut body_out);
                o.push_str(&body_out);
                box_scalar_operand(body, &names, &v)
            }
        };
        {
            let mut slots = self.defer_slots.borrow_mut();
            if !slots.is_empty() {
                o.push_str("    for (int __dk = __defer_n - 1; __dk >= 0; __dk--) {\n");
                o.push_str("        switch (__defers[__dk]) {\n");
                let snap: Vec<String> = std::mem::take(&mut *slots);
                for (idx, snippet) in snap.iter().enumerate() {
                    o.push_str(&format!("        case {idx}:\n"));
                    o.push_str(snippet);
                    o.push_str("\n            break;\n");
                }
                o.push_str("        default: break;\n");
                o.push_str("        }\n");
                o.push_str("    }\n");
            }
        }
        if let Some(b) = &block_body {
            if self.last_stmt_value(b, &mut names, &mut o).is_none() {
                o.push_str("    return zz_unit();\n");
            }
        } else {
            // Bare-body closure: clone the result before returning. The
            // `result_tmp` temp carries `cleanup(zz_release)`, which would
            // release the refcounted value after the return struct is copied
            // — a use-after-free for strs/dicts/etc. `zz_clone` bumps the
            // refcount so the returned value survives the cleanup.
            o.push_str(&format!("    return zz_clone({val});\n"));
        }
        o.push_str("}\n");
        o
    }

    /// Lower `try inner` / `inner?`: unwrap Option/Result or early-return.
    ///
    /// Emission strategy (zero-overhead, mirrors the VM `TryOp` logic):
    /// the inner value is hoisted into a `zz_value` temp; on the error
    /// arm we `return` the converted error, otherwise the expression
    /// evaluates to the unwrapped payload (`zz_match_some` / `zz_match_ok`).
    ///
    /// Conversion (`try_resolutions` with different source/target error
    /// types) calls the checker's `convert_to_` impl as a direct C call:
    /// impl methods go through the struct-pointer convention
    /// (`zz_fn_T__convert_to_U(&err, NULL, 0)`), plain functions through
    /// the args-array convention.
    pub(crate) fn emit_try(
        &self,
        inner: &Expr,
        span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let inner_val = self.emit_expr(inner, names, out);
        let inner_boxed = box_scalar_operand(inner, names, &inner_val);
        let tmp = names.fresh("_try");
        out.push_str(&format!("    zz_value {tmp} = {inner_boxed};\n"));

        // Conversion target for this `try` site (`None` = identity).
        let convert: Option<String> = self.tp.try_converts.get(&span).cloned().unwrap_or(None);

        // Emit the early-return for a `Result` error payload held in `tmp`.
        let emit_result_err_return = |out: &mut String, names: &mut NameCtx, tmp: String| {
            if let Some(fname) = convert.clone() {
                let err_tmp = names.fresh("_try_err");
                let conv_tmp = names.fresh("_try_conv");
                let cf = format!("zz_fn_{}", mangle(&fname));
                let is_impl = self
                    .tp
                    .funcs
                    .get(&fname)
                    .and_then(|sig| sig.params.first().map(|(_, t)| t.clone()))
                    .map(|t| matches!(&t, zz_checker::Type::Struct(_, _)))
                    .unwrap_or(false);
                out.push_str(&format!(
                    "        zz_value {err_tmp} = zz_match_err({tmp});\n"
                ));
                if is_impl {
                    out.push_str(&format!(
                        "        zz_value {conv_tmp} = {cf}(&{err_tmp}, NULL, 0);\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "        zz_value {conv_tmp} = {cf}((zz_value[]){{ {err_tmp} }}, 1);\n"
                    ));
                }
                out.push_str(&format!("        zz_release(&{tmp});\n"));
                out.push_str(&format!("        return zz_variant_err({conv_tmp});\n"));
            } else {
                // Return the error payload directly: ownership transfers to
                // the caller via `return`. Do NOT `zz_release(&tmp)` first —
                // `zz_release_variant` nulls `tmp.payload`, which would make
                // `zz_main_result_code` see `tag == ZZ_RESULT_ERR` with a
                // NULL payload and silently exit 0 instead of reporting the
                // error (move_append_early_exit, http_tls_cert, ...).
                out.push_str(&format!("        return {tmp};\n"));
            }
        };

        match self.ty_at(names, inner.span()) {
            Some(zz_checker::Type::Option(_)) => {
                out.push_str(&format!("    if ({tmp}.tag == ZZ_OPTION_NONE) {{\n"));
                out.push_str(&format!("        zz_release(&{tmp});\n"));
                out.push_str("        return (zz_value){ZZ_OPTION_NONE, {0}};\n");
                out.push_str("    }\n");
                let res_tmp = names.fresh("_try_ok");
                out.push_str(&format!(
                    "    zz_value {res_tmp} = zz_match_some({tmp});\n    zz_release(&{tmp});\n"
                ));
                res_tmp
            }
            Some(zz_checker::Type::Result(_, _)) => {
                out.push_str(&format!("    if ({tmp}.tag == ZZ_RESULT_ERR) {{\n"));
                emit_result_err_return(out, names, tmp.clone());
                out.push_str("    }\n");
                let res_tmp = names.fresh("_try_ok");
                out.push_str(&format!(
                    "    zz_value {res_tmp} = zz_match_ok({tmp});\n    zz_release(&{tmp});\n"
                ));
                res_tmp
            }
            // Unresolved/dynamic operand: guard both tags. The error arm
            // applies the conversion when one was resolved; otherwise the
            // value is already the correct error variant to return as-is.
            // The happy path dispatches on the runtime tag into a result
            // temp (the checker rejects `?` on uninferred types, so this
            // arm is defensive-only).
            _ => {
                out.push_str(&format!("    if ({tmp}.tag == ZZ_RESULT_ERR) {{\n"));
                emit_result_err_return(out, names, tmp.clone());
                out.push_str("    }\n");
                out.push_str(&format!("    if ({tmp}.tag == ZZ_OPTION_NONE) {{\n"));
                out.push_str(&format!("        zz_release(&{tmp});\n"));
                out.push_str("        return (zz_value){ZZ_OPTION_NONE, {0}};\n");
                out.push_str("    }\n");
                let res_tmp = names.fresh("_try_ok");
                out.push_str(&format!("    zz_value {res_tmp};\n"));
                out.push_str(&format!(
                    "    if ({tmp}.tag == ZZ_OPTION_SOME) {{ {res_tmp} = zz_match_some({tmp}); }} else {{ {res_tmp} = zz_match_ok({tmp}); }}\n    zz_release(&{tmp});\n"
                ));
                res_tmp
            }
        }
    }

    /// Raw comparison for `_u` bodies: `Eq/Ne/Lt/Gt/Le/Ge` with
    /// verifiably-raw numeric operands emits `(bool)(a <op> b)`.
    /// Returns `None` when the boxed `zz_binop` path must stay (pow,
    /// non-numeric operands, mixed bool/numeric whose runtime semantics
    /// differ from C promotion). The `(bool)` marker keeps downstream
    /// classifiers (boxing, returns, conds) honest.
    pub(crate) fn emit_raw_cmp(
        &self,
        op: &zz_frontend::ast::BinOp,
        left: &Expr,
        right: &Expr,
        l: &str,
        r: &str,
        names: &NameCtx,
    ) -> Option<String> {
        use zz_frontend::ast::BinOp::{Eq, Ge, Gt, Le, Lt, Ne};
        let c_op = match op {
            Eq => "==",
            Ne => "!=",
            Lt => "<",
            Gt => ">",
            Le => "<=",
            Ge => ">=",
            _ => return None,
        };
        let lraw = crate::context::raw_scalar_text(left, l, names)?;
        let rraw = crate::context::raw_scalar_text(right, r, names)?;
        // Same-type numerics, plus int/float promotion (the runtime
        // promotes the same way). Mixed bool/numeric stays boxed: C
        // promotion (`true == 1`) disagrees with tag-dispatched `zz_binop`.
        let pair = (lraw.1, rraw.1);
        match pair {
            ("int64_t", "int64_t") | ("double", "double") | ("bool", "bool") => {}
            ("int64_t", "double") | ("double", "int64_t") => {}
            _ => return None,
        }
        Some(format!("(bool)({} {c_op} {})", lraw.0, rraw.0))
    }

    /// True when an argument expression is already a boxed `zz_value`
    /// (never a raw struct/scalar needing representation conversion):
    /// plain locals of boxed type only. Conservative by design — anything
    /// else keeps today's defensive paths.
    fn arg_is_boxed(a: &Expr, names: &NameCtx) -> bool {
        match a {
            Expr::Ident { name, .. } => {
                matches!(names.lookup_type(name), Some("zz_value"))
                    && !super::move_elide::is_moved_type(names.lookup_type(name))
            }
            _ => false,
        }
    }

    /// Read-only verdict for one callee parameter position: true only
    /// when escape analysis proved the parameter never outlives the call.
    /// Missing entries (natives, methods, unknown callees, arity drift)
    /// answer false, preserving today's clone behavior.
    pub(crate) fn param_is_readonly(
        masks: &std::collections::HashMap<String, Vec<bool>>,
        cname: &str,
        idx: usize,
    ) -> bool {
        masks
            .get(cname)
            .and_then(|m| m.get(idx))
            .copied()
            .unwrap_or(false)
    }

    // ── Math native inlining: raw libm calls on unboxed doubles ───────────

    /// Map an embedded-C math native impl name to its libm twin + arg count.
    /// Only natives whose C twin is a pure `double → double` (or `double,double → double`)
    /// libm function are eligible; `pow` stays pure-ZZ (Taylor body lowered by AOT)
    /// to avoid ~1 ulp libm-vs-Taylor divergence; `clamp` is emitted as a ternary.
    const MATH_NATIVE_LIBM: &[(&str, &str, usize)] = &[
        ("zz_math_sin", "sin", 1),
        ("zz_math_cos", "cos", 1),
        ("zz_math_tan", "tan", 1),
        ("zz_math_asin", "asin", 1),
        ("zz_math_acos", "acos", 1),
        ("zz_math_atan", "atan", 1),
        ("zz_math_log", "log", 1),
        ("zz_math_log10", "log10", 1),
        ("zz_math_exp", "exp", 1),
        ("zz_math_sqrt", "sqrt", 1),
    ];

    /// Try to emit a math native call as raw C on unboxed `double`s, bypassing
    /// the `zz_value` box/unbox round-trip through `zz_call_nativeN`.
    ///
    /// Returns `Some(c_expr)` when every arg is provably `int64_t` or `double`
    /// (so `scalar_operand_c` yields a raw C expression) and the native has a
    /// direct libm twin. Returns `None` to fall through to the boxed path.
    fn try_emit_math_native_raw(
        effective_name: &str,
        args: &[Expr],
        names: &NameCtx,
    ) -> Option<String> {
        // --- unary libm twins ---------------------------------------------
        if let Some((_name, c_func, _n_args)) = Self::MATH_NATIVE_LIBM
            .iter()
            .find(|(n, _, _)| *n == effective_name)
        {
            let n_args = *_n_args;
            if args.len() != n_args {
                return None;
            }
            let mut c_args = Vec::with_capacity(n_args);
            for arg in args {
                let t = scalar_operand_type(arg, names)?;
                if t != "int64_t" && t != "double" {
                    return None;
                }
                let c = scalar_operand_c(arg, names)?;
                let c = if t == "int64_t" {
                    format!("(double)({c})")
                } else {
                    c
                };
                c_args.push(c);
            }
            return Some(format!("(double)({c_func}({}))", c_args.join(", ")));
        }

        // --- math.abs → fabs(x) for float args ------------------------------
        // math.abs<T: Num + Ord> returns T. For int input, the pure-ZZ body
        // returns int; fabs() returns double, so abs must NOT use the fast
        // path (would change return type for int args, breaking VM/AOT
        // bit-identity). Keep abs on the pure-ZZ lowered body for AOT.
        if effective_name == "zz_math_abs" {
            return None;
        }

        // --- math.floor/ceil → (int64_t)floor/ceil(x) -----------------------
        // ZZ floor/ceil return Int (int64_t). Emit raw C cast so the result
        // stays unboxed; emit_binop casts int64_t→double when adding to a
        // double accumulator, keeping the whole chain raw.
        if effective_name == "zz_math_floor" || effective_name == "zz_math_ceil" {
            if args.len() != 1 {
                return None;
            }
            let t = scalar_operand_type(&args[0], names)?;
            if t != "double" {
                return None;
            }
            let c = scalar_operand_c(&args[0], names)?;
            let c_func = if effective_name == "zz_math_floor" {
                "floor"
            } else {
                "ceil"
            };
            return Some(format!("(int64_t){c_func}({c})"));
        }

        // --- math.clamp(val, min, max) → ternary --------------------------
        if effective_name == "zz_math_clamp" && args.len() == 3 {
            let mut c_args = Vec::with_capacity(3);
            for arg in args {
                let t = scalar_operand_type(arg, names)?;
                if t != "int64_t" && t != "double" {
                    return None;
                }
                let c = scalar_operand_c(arg, names)?;
                let c = if t == "int64_t" {
                    format!("(double)({c})")
                } else {
                    c
                };
                c_args.push(c);
            }
            let (a, b, c) = (&c_args[0], &c_args[1], &c_args[2]);
            // clamp(v, lo, hi) = (v < lo ? lo : (v > hi ? hi : v))
            return Some(format!(
                "(double)(({} < {}) ? {} : (({} > {}) ? {} : {}))",
                a, b, b, a, c, c, a
            ));
        }

        None
    }

    // ── Math native inlining with unboxing for boxed arguments ────────────

    /// Map an embedded-C math native impl name to its libm twin + arg count.
    /// Same as MATH_NATIVE_LIBM but for the boxed-argument variant.
    const MATH_NATIVE_LIBM_BOXED: &[(&str, &str, usize)] = &[
        ("zz_math_sin", "sin", 1),
        ("zz_math_cos", "cos", 1),
        ("zz_math_tan", "tan", 1),
        ("zz_math_asin", "asin", 1),
        ("zz_math_acos", "acos", 1),
        ("zz_math_atan", "atan", 1),
        ("zz_math_log", "log", 1),
        ("zz_math_log10", "log10", 1),
        ("zz_math_exp", "exp", 1),
    ];

    /// Try to emit a math native call as raw C, unboxing `zz_value` arguments
    /// based on their ZZ-level types. This handles the common case where
    /// local variables are `zz_value` at the C level but have a known ZZ type
    /// (Float or Int) from the type checker.
    ///
    /// Returns `Some(c_expr)` producing a `zz_value`, `None` to fall through.
    fn try_emit_math_native_raw_boxed(
        &self,
        effective_name: &str,
        args: &[Expr],
        names: &NameCtx,
    ) -> Option<String> {
        let (c_func, n_args) = Self::MATH_NATIVE_LIBM_BOXED
            .iter()
            .find(|(n, _, _)| *n == effective_name)
            .map(|(_, f, n)| (*f, *n))?;

        if args.len() != n_args {
            return None;
        }

        let mut c_args = Vec::with_capacity(n_args);
        let mut concrete_tys: Vec<zz_checker::Type> = Vec::with_capacity(args.len());
        for arg in args {
            let zz_ty = match arg {
                Expr::Ident { name, .. } => names.checker_types.get(name)?,
                Expr::Path { parts, .. } => names.checker_types.get(&parts.join("."))?,
                _ => return None,
            };
            let cid = match arg {
                Expr::Ident { name, .. } => names.lookup(name)?,
                Expr::Path { parts, .. } => names.lookup(&parts.join("."))?,
                _ => return None,
            };
            let unboxed = match zz_ty {
                zz_checker::Type::Float => format!("({cid}).f"),
                zz_checker::Type::Int => format!("(double)({cid}).i"),
                _ => return None,
            };
            concrete_tys.push(zz_ty.clone());
            c_args.push(unboxed);
        }

        // All math functions in this list return double. Box as zz_float.
        // Also record for monomorphized function emission.
        self.monomorphizations_needed
            .borrow_mut()
            .insert((effective_name.to_string(), concrete_tys.clone()));
        Some(format!("zz_float({}({}))", c_func, c_args.join(", ")))
    }

    // ── Len native inlining: raw C field access ──────────────────────────

    /// Try to emit `len(x)` as a raw C field access, bypassing the
    /// `zz_call_native1(zz_len, ...)` box/unbox round-trip.
    ///
    /// Only fires when `x` is an `Expr::Ident` or `Expr::Path` whose ZZ type
    /// is known at compile time (array, dict, bytes, str). Uses
    /// `names.checker_types` (ZZ-level types) rather than
    /// `names.lookup_type` (C-level types), since locals are always `zz_value`
    /// at the C level.
    ///
    /// Returns `Some(c_expr)` on success, `None` to fall through.
    fn try_emit_len_raw(&self, arg: &Expr, names: &NameCtx) -> Option<String> {
        match arg {
            Expr::Ident { name, .. } => {
                let zz_ty = names.checker_types.get(name)?;
                self.len_raw_for_zz_type(name, zz_ty, names)
            }
            Expr::Path { parts, .. } => {
                let joined = parts.join(".");
                let zz_ty = names.checker_types.get(&joined)?;
                self.len_raw_for_zz_type(&joined, zz_ty, names)
            }
            _ => None,
        }
    }

    /// Emit the raw C expression for `len(x)` given the resolved name and ZZ type.
    fn len_raw_for_zz_type(
        &self,
        name: &str,
        zz_ty: &zz_checker::Type,
        names: &NameCtx,
    ) -> Option<String> {
        let cid = names.lookup(name)?;

        match zz_ty {
            zz_checker::Type::Array(_) | zz_checker::Type::Tuple(_) => {
                Some(format!("zz_int((int64_t)({cid}).arr->len)"))
            }
            zz_checker::Type::Dict(_, _) => Some(format!("zz_int((int64_t)({cid}).dict->len)")),
            zz_checker::Type::Bytes => Some(format!("zz_int((int64_t)({cid}).bytes->len)")),
            zz_checker::Type::Str => Some(format!("zz_int((int64_t)zz_str_char_len(({cid}).s))")),
            _ => None,
        }
    }

    /// applying the closure body directly to each element, avoiding the
    /// per-element indirect closure call via `zz_iter_map`/`zz_iter_filter`.
    ///
    /// Only fires for:
    ///   - `map(items, |x: T| expr)` or `filter(items, |x: T| expr)`
    ///   - `x` is a scalar (int/float/bool) with no default value
    ///   - the closure captures nothing
    ///   - the body is a single expression
    fn try_emit_map_filter_inline(
        &self,
        effective_name: &str,
        ordered_args: &[&Expr],
        names: &mut NameCtx,
        out: &mut String,
    ) -> Option<String> {
        if !matches!(effective_name, "zz_iter_map" | "zz_iter_filter") {
            return None;
        }
        if ordered_args.len() != 2 {
            return None;
        }
        let Expr::Closure { params, body, .. } = ordered_args[1] else {
            return None;
        };
        if params.len() != 1 || params[0].default.is_some() {
            return None;
        }
        let param = &params[0];
        let param_ctype = match param.ty.as_ref().map(|t| &t.kind) {
            Some(zz_frontend::ast::TyKind::Int) => "int64_t",
            Some(zz_frontend::ast::TyKind::Float) => "double",
            Some(zz_frontend::ast::TyKind::Bool) => "bool",
            _ => return None,
        };
        // No captures allowed: keep the inlining simple and correct.
        let param_names: Vec<String> = params.iter().map(|p| p.name.name.clone()).collect();
        let free_vars = zz_hir::closure_free_vars(&param_names, body, &self.global_set);
        if !free_vars.is_empty() {
            return None;
        }

        let is_map = effective_name == "zz_iter_map";

        // Emit the input array into a temp for repeated indexed reads.
        let input_cid = names.fresh("_in");
        let input_val = self.emit_expr(ordered_args[0], names, out);
        // Natives borrow Ident args (no clone), so input_cid is a shallow copy
        // of a borrowed zz_value — read-only, nothing to release at the end.
        out.push_str(&format!("    zz_value {input_cid} = {input_val};\n"));
        let len_cid = names.fresh("_n");
        out.push_str(&format!("    size_t {len_cid} = {input_cid}.arr->len;\n"));

        let out_cid = names.fresh("_out");
        out.push_str(&format!(
            "    zz_value {out_cid} = zz_array_new_sized({len_cid});\n"
        ));

        // Bind the closure parameter to the raw array element. Bounds are
        // eliminated because we iterate 0..len ourselves.
        let param_cid = names.enter_with_type(&param.name.name, param_ctype);
        let elem_field = match param_ctype {
            "int64_t" => "i",
            "double" => "f",
            "bool" => "b",
            _ => "i",
        };

        let mut body_out = String::new();
        let body_val = self.emit_expr(body, names, &mut body_out);
        out.push_str(&body_out);

        if is_map {
            // body result is boxed for the array element slot.
            let body_boxed = box_scalar_operand(body, names, &body_val);
            out.push_str(&format!(
                "    for (size_t __i = 0; __i < {len_cid}; __i++) {{\n        {param_ctype} {param_cid} = {input_cid}.arr->items[__i].{elem_field};\n        zz_array_push({out_cid}.arr, {body_boxed});\n    }}\n"
            ));
        } else {
            // filter: push the input element when the body is truthy.
            let body_truthy = format!("zz_truthy({body_val})");
            out.push_str(&format!(
                "    for (size_t __i = 0; __i < {len_cid}; __i++) {{\n        {param_ctype} {param_cid} = {input_cid}.arr->items[__i].{elem_field};\n        if ({body_truthy}) {{\n            zz_array_push({out_cid}.arr, {input_cid}.arr->items[__i]);\n        }}\n    }}\n"
            ));
        }

        Some(out_cid.to_string())
    }

    /// Checker-resolved call target for `call_node`, mapped to the
    /// `(callee name, optional receiver)` pair codegen expects.
    fn resolve_call_resolution(
        &self,
        call_node: zz_frontend::ast::NodeId,
        callee: &Expr,
        names: &NameCtx,
    ) -> Option<(String, Option<Expr>)> {
        match self.tp.resolution(call_node)? {
            zz_checker::Resolution::CallTarget { target, .. } => Some((target.clone(), None)),
            zz_checker::Resolution::MethodTarget {
                target, trait_id, ..
            } => {
                // Bounded-generic trait calls are dispatched by
                // `lower_trait_call` before this fast path.
                if trait_id.is_some() {
                    return None;
                }
                let recv = self.receiver_for_target(target, callee, names)?;
                Some((target.clone(), Some(recv)))
            }
            _ => None,
        }
    }

    fn receiver_for_target(&self, target: &str, callee: &Expr, names: &NameCtx) -> Option<Expr> {
        match callee {
            Expr::Field { obj, .. } => Some((**obj).clone()),
            Expr::Path { parts, span, .. } if parts.len() >= 2 => {
                let mut recv: Option<Expr> = None;
                for split in (1..parts.len()).rev() {
                    let recv_parts = &parts[..split];
                    let joined = recv_parts.join(".");
                    let tail = recv_parts.last()?.clone();
                    let joined_hit = names.lookup(&joined).is_some();
                    let tail_hit = names.lookup(&tail).is_some();
                    if !joined_hit && !tail_hit {
                        continue;
                    }
                    let base = if split + 1 == parts.len() {
                        let name = if joined_hit { joined } else { tail };
                        Expr::Ident {
                            name,
                            span: *span,
                            node_id: zz_frontend::ast::NodeId::default(),
                        }
                    } else {
                        Expr::Path {
                            parts: parts[..parts.len() - 1].to_vec(),
                            span: *span,
                            node_id: zz_frontend::ast::NodeId::default(),
                        }
                    };
                    recv = Some(base);
                    break;
                }
                let mut recv = recv.unwrap_or_else(|| {
                    if parts.len() == 2 {
                        Expr::Ident {
                            name: parts[0].clone(),
                            span: *span,
                            node_id: zz_frontend::ast::NodeId::default(),
                        }
                    } else {
                        Expr::Path {
                            parts: parts[..parts.len() - 1].to_vec(),
                            span: *span,
                            node_id: zz_frontend::ast::NodeId::default(),
                        }
                    }
                });
                // Promoted method: `u.area()` targeting `Base.area` needs the
                // embedded receiver path `u.Base`.
                if let Expr::Ident { name: obj_name, .. } = &recv {
                    if let Some((defining, _)) = target.rsplit_once('.') {
                        let defining_bare = defining.rsplit('.').next().unwrap_or(defining);
                        let first_span = zz_frontend::span::Span::new(
                            span.start,
                            span.start + obj_name.len() as u32,
                        );
                        if let Some(rs) = self.dispatch_struct_name(
                            names,
                            names.lookup_type(obj_name),
                            obj_name,
                            first_span,
                        ) {
                            let rs_bare = rs.rsplit('.').next().unwrap_or(&rs);
                            if rs_bare != defining_bare {
                                if let Some(path) = self.embedded_field_path(&rs, defining_bare) {
                                    if !path.is_empty() {
                                        let mut p = vec![obj_name.clone()];
                                        p.extend(path);
                                        recv = Expr::Path {
                                            parts: p,
                                            span: first_span,
                                            node_id: zz_frontend::ast::NodeId::default(),
                                        };
                                    }
                                }
                            }
                        }
                    }
                }
                Some(recv)
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_call(
        &self,
        callee: &Expr,
        args: &[Expr],
        named: &[(Ident, Expr)],
        call_node: zz_frontend::ast::NodeId,
        call_span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
        stmt_direct: bool,
    ) -> String {
        // `stmt_direct` arrives from `emit_expr` (single funnel above):
        // only a suspendable call sitting directly in statement position
        // qualifies for the green yield sequence; nested calls observed
        // `false` and keep the blocking path.
        // Resolve callee name — handle method dispatch for Path/Field expressions.
        // Returns (cname, method_receiver) where method_receiver is the owned Expr
        // to insert as the first argument for method calls like `x.push(4)`.

        // ── static trait dispatch ────────────────────────────────────────
        // A generic receiver (`s.draw()` where `s: T`, `T: Draw`) has no
        // concrete `Type.method` to resolve — generics are erased before
        // codegen. Route the call through the per-(trait, method)
        // dispatcher, which selects the implementor from the receiver's
        // runtime type name (exactly what the VM's `{type_name}.{method}`
        // lookup does). Runs before every other resolution so neither a
        // lone `*.draw` function nor a `*.<method>` suffix scan can capture
        // a trait call.
        if let Some((recv, method)) = Self::split_method_callee(callee) {
            if let Some(call) = self.lower_trait_call(&recv, &method, args, named, names, out) {
                return call;
            }
        }

        let (mut cname, mut method_receiver): (String, Option<Expr>) = if let Some(resolved) =
            self.resolve_call_resolution(call_node, callee, names)
        {
            resolved
        } else {
            match callee {
                Expr::Ident { name, .. } => {
                    // Selective-import aliases (`rts` from
                    // `import std.fs(read_to_string as rts)`) resolve to their
                    // canonical native — but never shadow a real local binding.
                    let resolved = if names.lookup(name).is_none() {
                        self.import_fn_aliases
                            .get(name)
                            .cloned()
                            .unwrap_or_else(|| name.clone())
                    } else {
                        name.clone()
                    };
                    (resolved, None)
                }
                Expr::Path { parts, span, .. } if parts.len() == 2 => {
                    // Module-namespace collision: the loader qualifies same-file
                    // calls (`greet_user` in `server.zz` -> `server.greet_user`),
                    // which collides with a local of the same name as the file
                    // stem (`server := http.server()`). An exact function match
                    // is a direct call, never a method on the local.
                    let joined = parts.join(".");
                    if self.reachable_funcs.contains(&joined) || self.tp.funcs.contains_key(&joined)
                    {
                        // Namespace-alias copies (`f.write` from
                        // `import std.fs as f`) match here because the loader
                        // registers them in funcs — but they have no native of
                        // their own, so the call would lower to a bodyless
                        // `zz_fn_f__write` stub (silent no-op). Resolve to the
                        // canonical name (`std.fs.write`) when only it has a
                        // native impl. User-function aliases are untouched
                        // (neither spelling has a native), as are shadowed
                        // locals (exact-match rule above still wins for them).
                        let obj_name = &parts[0];
                        let method = &parts[1];
                        let cname = if names.lookup(obj_name).is_none() {
                            match self.import_ns_aliases.get(obj_name) {
                                Some(head) => {
                                    let resolved = format!("{head}.{method}");
                                    // Bodies live under canonical names (seed
                                    // copies under the alias have none): when
                                    // the alias spelling has neither a native
                                    // impl nor a definition but a canonical
                                    // spelling does, call the canonical one.
                                    // The `std.`-stripped form covers stdlib
                                    // definitions (`std.path.join` is defined
                                    // as `path.join`).
                                    let mut cands = vec![resolved.clone()];
                                    if let Some(stripped) = resolved.strip_prefix("std.") {
                                        cands.push(stripped.to_string());
                                    }
                                    let joined_ok = native_supported(&joined)
                                        || self.find_func_def(&joined).is_some();
                                    if !joined_ok {
                                        if let Some(hit) = cands.into_iter().find(|c| {
                                            native_supported(c) || self.find_func_def(c).is_some()
                                        }) {
                                            hit
                                        } else {
                                            joined
                                        }
                                    } else {
                                        joined
                                    }
                                }
                                None => joined,
                            }
                        } else {
                            joined
                        };
                        (cname, None)
                    } else {
                        let obj_name = &parts[0];
                        let method = &parts[1];
                        if names.lookup(obj_name).is_some() {
                            // obj_name is a LOCAL variable — this is a method call.
                            let first_ident_end = span.start + obj_name.len() as u32;
                            let first_ident_span =
                                zz_frontend::span::Span::new(span.start, first_ident_end);

                            // Struct method dispatch: if the local's C type is a
                            // struct (e.g. `zz_struct_mod__Rectangle`), look up
                            // `<StructType>.<method>` in `reachable_funcs` (impl
                            // methods are stored as `Type.method` using the
                            // un-mangled struct name like `mod.Rectangle`). This
                            // handles `rect.area()` regardless of whether `rect`
                            // is bare or module-prefixed. Boxed structs (C type
                            // `zz_value`, e.g. containing strings) resolve through
                            // the checker's type map instead; embedded promotion
                            // (`u.area()` → `Base.area`) applies to both shapes.
                            let struct_dispatch: Option<(String, Expr)> = self
                                .dispatch_struct_name(
                                    names,
                                    names.lookup_type(obj_name),
                                    obj_name,
                                    first_ident_span,
                                )
                                .and_then(|unmangled| {
                                    self.struct_method_target(&unmangled, method).map(
                                        |(impl_name, path)| {
                                            let recv = if path.is_empty() {
                                                Expr::Ident {
                                                    name: obj_name.clone(),
                                                    span: first_ident_span,
                                                    node_id: zz_frontend::ast::NodeId::default(),
                                                }
                                            } else {
                                                let mut parts = vec![obj_name.clone()];
                                                parts.extend(path);
                                                Expr::Path {
                                                    parts,
                                                    span: first_ident_span,
                                                    node_id: zz_frontend::ast::NodeId::default(),
                                                }
                                            };
                                            (impl_name, recv)
                                        },
                                    )
                                });
                            // Enum-typed local (always boxed erasure):
                            // resolve `Enum.method` the same way.
                            let enum_dispatch: Option<(String, Expr)> = self
                                .checker_enum_of(names, obj_name, Some(first_ident_span))
                                .and_then(|ename| {
                                    self.enum_method_target(&ename, method).map(|impl_name| {
                                        let recv = Expr::Ident {
                                            name: obj_name.clone(),
                                            span: first_ident_span,
                                            node_id: zz_frontend::ast::NodeId::default(),
                                        };
                                        (impl_name, recv)
                                    })
                                });
                            if let Some((c, r)) = struct_dispatch {
                                (c, Some(r))
                            } else if let Some((c, r)) = enum_dispatch {
                                (c, Some(r))
                            } else if self.is_func_field_call(parts, names) {
                                // Func-typed struct field (`e.run(...)` where
                                // `run: func...`): not a method — the sentinel
                                // routes past every resolver to the
                                // indirect-closure path, which evaluates the
                                // field read and emits `zz_call_closure`.
                                (Self::FUNC_FIELD_CNAME.to_string(), None)
                            } else {
                                // Use the receiver's type from the type checker to
                                // select the correct namespace. Without this, the
                                // generic loop picks "vec" before "str" for methods
                                // like `.contains()` that exist on multiple types.
                                let mut found_ns = "";
                                // Try type-based dispatch: resolve the receiver
                                // variable's type from every available table
                                // (checker bindings, NameCtx checker types, the
                                // module-global list, and the C type string) and
                                // map it to the matching method namespace.
                                let recv_type_ns = self.receiver_type_ns(names, obj_name);
                                // Also check the type checker's span_types map
                                // using the receiver's source span.
                                let span_type_ns =
                                    if let Some(zzty) = self.ty_at(names, first_ident_span) {
                                        match zzty {
                                            zz_checker::Type::Str => Some("str"),
                                            zz_checker::Type::Int => Some("int"),
                                            zz_checker::Type::Array(_) => Some("vec"),
                                            zz_checker::Type::Dict(_, _) => Some("dict"),
                                            zz_checker::Type::Option(_) => Some("option"),
                                            zz_checker::Type::Result(_, _) => Some("result"),
                                            zz_checker::Type::Db => Some("sqlz"),
                                            zz_checker::Type::TcpStream
                                            | zz_checker::Type::TcpListener => Some("net"),
                                            zz_checker::Type::HttpServer
                                            | zz_checker::Type::Response
                                            | zz_checker::Type::HttpRequest => Some("http"),
                                            zz_checker::Type::Json => Some("json"),
                                            zz_checker::Type::Bytes => Some("bytes"),
                                            zz_checker::Type::Chan => Some("chan"),
                                            zz_checker::Type::Opaque(tag) => Some(intern_tag(tag)),
                                            _ => None,
                                        }
                                    } else {
                                        None
                                    };
                                let type_ns = recv_type_ns.or(span_type_ns).unwrap_or("");
                                if !type_ns.is_empty() {
                                    let candidate = format!("{type_ns}.{method}");
                                    let std_candidate = format!("std.{type_ns}.{method}");
                                    if self.ns_method_usable(type_ns, method)
                                        && (self.reachable_natives.contains(&candidate)
                                        || self.reachable_natives.contains(&std_candidate)
                                        || native_supported(&candidate)
                                        // ZZ impl methods on builtins (`impl int { double }`,
                                        // `impl str { shout }`) are regular ZZ functions,
                                        // not C natives — accept them too.
                                        || self.tp.funcs.contains_key(&candidate)
                                        || self.tp.funcs.contains_key(&std_candidate))
                                    {
                                        found_ns = type_ns;
                                    }
                                }
                                // Fallback: generic namespace search (untyped
                                // receivers, e.g. variables without type annotations).
                                // Arity-aware: among reachable candidates prefer
                                // the one matching the call's value count
                                // (receiver + args) — the checker approved exactly
                                // that many, so a mismatching first hit (e.g.
                                // 3-value `str.find` for 2-value `ph.find(x)`)
                                // could never have compiled.
                                if found_ns.is_empty() {
                                    let namespaces = [
                                        "vec", "str", "dict", "option", "result", "http", "sqlz",
                                        "db", "file",
                                    ];
                                    let nvalues = args.len() + 1; // method receiver always prepends here (match-arm dispatch on a local);
                                    let reachable_ns: Vec<&str> = namespaces
                                        .into_iter()
                                        .filter(|ns| {
                                            let candidate = format!("{ns}.{method}");
                                            let std_candidate = format!("std.{ns}.{method}");
                                            self.ns_method_usable(ns, method)
                                                && (self.reachable_natives.contains(&candidate)
                                                    || self
                                                        .reachable_natives
                                                        .contains(&std_candidate))
                                        })
                                        .collect();
                                    let typed_ns = if reachable_ns.contains(&"option")
                                        && reachable_ns.contains(&"result")
                                    {
                                        // `obj_name` is module-qualified for top-level locals
                                        // (e.g. `unwrap_probe.opt_some`), and `tp.bindings` /
                                        // `names.checker_types` are keyed by that same qualified
                                        // name. Stripping to the bare name (`.rsplit('.').next()`)
                                        // misses the entry, so an `Option` receiver falls through
                                        // to the `result.*` default below. Use the qualified name.
                                        let receiver_ty = self
                                            .tp
                                            .bindings
                                            .get(obj_name)
                                            .or_else(|| names.checker_types.get(obj_name))
                                            .cloned();
                                        match receiver_ty {
                                            Some(zz_checker::Type::Result(_, _)) => Some("result"),
                                            Some(zz_checker::Type::Option(_)) => Some("option"),
                                            Some(_) => None,
                                            None => {
                                                // Binding table lacks the receiver (e.g. constructor-
                                                // inferred locals). Consult the span-resolved type
                                                // before defaulting unwrap-ish methods to "result".
                                                let span_ty = self
                                                    .ty_at(names, first_ident_span)
                                                    .and_then(|ty| match ty {
                                                        zz_checker::Type::Option(_) => {
                                                            Some("option")
                                                        }
                                                        zz_checker::Type::Result(_, _) => {
                                                            Some("result")
                                                        }
                                                        _ => None,
                                                    });
                                                match span_ty {
                                                    Some(ns) => Some(ns),
                                                    None => {
                                                        if method == "unwrap"
                                                            || method == "unwrap_or"
                                                            || method == "expect"
                                                        {
                                                            Some("result")
                                                        } else {
                                                            None
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        None
                                    };
                                    if let Some(ns) = typed_ns {
                                        found_ns = ns;
                                    } else if let Some(ns) =
                                        crate::pick_arity(reachable_ns, method, nvalues)
                                    {
                                        found_ns = ns;
                                    }
                                }
                                if found_ns.is_empty() {
                                    // Reachable-based dynamic scan FIRST (FFI-module
                                    // namespaces like regexp, uuid, file, … plus any
                                    // embedded namespace): any reachable
                                    // `<ns>.<method>` wins, sorted for determinism.
                                    // This must precede the `native_supported`
                                    // fallback below: global support without
                                    // reachability misroutes (e.g. `f.close()` on a
                                    // file handle would pick `sqlz.close`, which is
                                    // always "supported" but not reachable here).
                                    let suffix = format!(".{method}");
                                    let mut cands: Vec<&str> = self
                                        .reachable_natives
                                        .iter()
                                        .filter_map(|n| {
                                            n.strip_suffix(suffix.as_str())
                                                .map(|ns| ns.strip_prefix("std.").unwrap_or(ns))
                                        })
                                        .filter(|ns| self.ns_method_usable(ns, method))
                                        .collect();
                                    cands.sort_unstable();
                                    cands.dedup();
                                    // Prefer the arity-matching candidate; else
                                    // the first with unknown arity; else empty
                                    // (every candidate provably wrong — fall
                                    // through to the last-resort site below).
                                    let nvalues = args.len() + 1; // method receiver always prepends here (match-arm dispatch on a local);
                                    if let Some(ns) = crate::pick_arity(cands, method, nvalues) {
                                        found_ns = ns;
                                    }
                                    // Last resort: match by native_impl — checks if
                                    // there's a C runtime function registered for
                                    // this method under any namespace, even when
                                    // reachability missed it. Arity-preferring
                                    // (see pick_method_ns); "regexp" covers
                                    // opaque-handle receivers whose match-bound
                                    // type never reached the callgraph.
                                    if found_ns.is_empty() {
                                        let namespaces = [
                                            "vec", "str", "dict", "option", "result", "http",
                                            "sqlz", "db", "file", "regexp",
                                        ];
                                        let nvalues = args.len() + 1; // method receiver always prepends here (match-arm dispatch on a local);
                                        if let Some(ns) =
                                            crate::pick_method_ns(namespaces, method, nvalues)
                                        {
                                            // Same once-per-process leak pattern
                                            // as opaque-tag namespaces above.
                                            found_ns = intern_tag(&ns);
                                        }
                                    }
                                    if found_ns.is_empty() {
                                        // No namespace resolved — the fallthrough
                                        // below emits a bare call and lets later
                                        // stages (checker/runtime) report it.
                                    }
                                }
                                if found_ns.is_empty() {
                                    // Free-function / bare-native method syntax
                                    // (mirrors the VM's `lookup_method_recv`
                                    // bare-callable-first rule and the checker's
                                    // Path-method `funcs.get(method)` branch):
                                    // `p.bump()` where `bump` is a free function
                                    // resolves to `bump(p)` — the receiver becomes
                                    // the first argument. Without this the call
                                    // lowers to `bump()` with the receiver dropped
                                    // (arity mismatch: the callee reads `args[0]`
                                    // out of bounds — Bug 8's garbage/hang/segfault).
                                    //
                                    // Name resolution has three shapes because the
                                    // loader namespaces top-level items by file
                                    // stem (`bump` → `m1.bump`) while the method
                                    // tail of a true receiver call stays bare
                                    // (locals shadow the namespace rewrite):
                                    //   1. bare `method` (harness/REPL programs),
                                    //   2. `{struct-ns}.{method}` (same-module
                                    //      free function — mirrors the checker's
                                    //      `Struct(sname)` → `{ns}.{method}`
                                    //      fallback),
                                    //   3. unique `*.{method}` suffix (mirrors the
                                    //      callgraph candidates + the bare-Ident
                                    //      `owned_fallback` below).
                                    let receiver = Expr::Ident {
                                        name: obj_name.clone(),
                                        span: first_ident_span,
                                        node_id: zz_frontend::ast::NodeId::default(),
                                    };
                                    let mut target: Option<String> = None;
                                    if self.reachable_funcs.contains(method)
                                        || self.tp.funcs.contains_key(method)
                                    {
                                        target = Some(method.clone());
                                    }
                                    if target.is_none() {
                                        if let Some(unmangled) = self.dispatch_struct_name(
                                            names,
                                            names.lookup_type(obj_name),
                                            obj_name,
                                            first_ident_span,
                                        ) {
                                            if let Some((ns, _)) = unmangled.rsplit_once('.') {
                                                let cand = format!("{ns}.{method}");
                                                if self.reachable_funcs.contains(&cand)
                                                    || self.tp.funcs.contains_key(&cand)
                                                {
                                                    target = Some(cand);
                                                }
                                            }
                                        }
                                    }
                                    if target.is_none() {
                                        let suffix = format!(".{method}");
                                        let mut hits: Vec<&String> = self
                                            .reachable_funcs
                                            .iter()
                                            .filter(|f| f.ends_with(&suffix))
                                            .collect();
                                        for k in self.tp.funcs.keys() {
                                            if k.ends_with(&suffix) && !hits.contains(&k) {
                                                hits.push(k);
                                            }
                                        }
                                        hits.retain(|h| self.is_real_callee(h));
                                        hits.sort_unstable();
                                        hits.dedup();
                                        if hits.len() == 1 {
                                            target = Some(hits[0].clone());
                                        }
                                    }
                                    if target.is_none()
                                        && (self.reachable_natives.contains(method)
                                            || native_supported(method))
                                    {
                                        // Bare native with an untyped receiver
                                        // (`xs.len()` missing type info → `len(xs)`).
                                        target = Some(method.clone());
                                    }
                                    match target {
                                        Some(t) => (t, Some(receiver)),
                                        None => {
                                            // Unknown — fall through to unit below.
                                            (method.clone(), None)
                                        }
                                    }
                                } else {
                                    let receiver = Expr::Ident {
                                        name: obj_name.clone(),
                                        span: first_ident_span,
                                        node_id: zz_frontend::ast::NodeId::default(),
                                    };
                                    (format!("{found_ns}.{method}"), Some(receiver))
                                }
                            }
                        } else {
                            // obj_name is NOT a local — it's a namespace like `vec`, `io`,
                            // or a module head alias (`f` from `import std.fs as f`).
                            let head = self
                                .import_ns_aliases
                                .get(obj_name)
                                .cloned()
                                .unwrap_or_else(|| obj_name.clone());
                            (format!("{head}.{method}"), None)
                        }
                    }
                }
                Expr::Path { parts, .. } => {
                    // Multi-segment Path call. Try to resolve as a method
                    // dispatch on a struct/typed receiver. Examples that hit
                    // this branch:
                    //   - `mod.rect.area()` — receiver is the namespaced local
                    //     `mod.rect`; the AOT walks the path from the end
                    //     (longest matching local first) to find the local
                    //     and uses its struct type to look up
                    //     `<StructType>.<method>` in funcs.
                    //   - `Token.Eof.is_eof()` — receiver is an inline unit
                    //     variant (no local exists); resolved against the HIR
                    //     enum table and emitted as a synthetic Path receiver
                    //     (which lowers to the variant object).
                    // Inline unit-variant receiver (`Token.Eof.is_eof()`):
                    // resolved against the HIR enum table; the synthetic Path
                    // receiver lowers to the variant object via the Path arm.
                    // `None` falls through to the regular dispatch below.
                    let inline_enum_recv: Option<(String, Expr)> = if parts.len() >= 3 {
                        let head2 = parts[..parts.len() - 2].join(".");
                        let resolved_head: &str =
                            if let Some(q) = self.import_fn_aliases.get(&head2) {
                                if self.tp.enums.contains_key(q) {
                                    q
                                } else {
                                    &head2
                                }
                            } else {
                                &head2
                            };
                        // Owned copy: `resolved_head` may borrow `head2`.
                        let resolved_head = resolved_head.to_string();
                        match self.tp.enums.get(&resolved_head) {
                            Some(sig)
                                if sig
                                    .variants
                                    .iter()
                                    .any(|(v, p)| v == &parts[parts.len() - 2] && p.is_none()) =>
                            {
                                let target = format!(
                                    "{resolved_head}.{}",
                                    parts.last().cloned().unwrap_or_default()
                                );
                                if self.reachable_funcs.contains(&target)
                                    || self.tp.funcs.contains_key(&target)
                                {
                                    Some((
                                        target,
                                        Expr::Path {
                                            parts: parts[..parts.len() - 1].to_vec(),
                                            span: callee.span(),
                                            node_id: zz_frontend::ast::NodeId::default(),
                                        },
                                    ))
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    if let Some((target, recv_expr)) = inline_enum_recv {
                        (target, Some(recv_expr))
                    } else if parts.len() >= 2 {
                        // Same collision rule as the 2-part arm above: an exact
                        // user-function match is a direct call even when a local
                        // shares the head segment.
                        let joined = parts.join(".");
                        if self.reachable_funcs.contains(&joined)
                            || self.tp.funcs.contains_key(&joined)
                        {
                            (joined, None)
                        } else if let Some((recv_cname, recv_expr)) =
                            self.resolve_path_receiver(parts, names)
                        {
                            (recv_cname, Some(recv_expr))
                        } else if names.lookup(&parts[0]).is_some() {
                            // Head is a local but no impl target matched
                            // (`o.inner.bump()` with free `bump`): the tail is
                            // a free-function call on the head chain. Resolve
                            // it and keep the chain as receiver instead of
                            // emitting a bogus `o.inner.bump` direct call
                            // (which lowers to unit / reads OOB).
                            let method = parts.last().cloned().unwrap_or_default();
                            let recv_expr = Expr::Path {
                                parts: parts[..parts.len() - 1].to_vec(),
                                span: callee.span(),
                                node_id: zz_frontend::ast::NodeId::default(),
                            };
                            // Func-typed struct field on a longer path
                            // (`a.b.run(...)`): same value-call route as the
                            // 2-part arm (sentinel → indirect closure).
                            if self.is_func_field_call(parts, names) {
                                (Self::FUNC_FIELD_CNAME.to_string(), None)
                            } else {
                                match self.field_free_target(&method, None) {
                                    Some(t) => (t, Some(recv_expr)),
                                    None => {
                                        let mut fixed = parts.clone();
                                        if let Some(head) = self.import_ns_aliases.get(&parts[0]) {
                                            fixed[0] = head.clone();
                                        }
                                        (fixed.join("."), None)
                                    }
                                }
                            }
                        } else {
                            // Module head aliases (`pg` from
                            // `import std.sqlz.postgres as pg`) rewrite the head.
                            let mut fixed = parts.clone();
                            if let Some(head) = self.import_ns_aliases.get(&parts[0]) {
                                fixed[0] = head.clone();
                            }
                            (fixed.join("."), None)
                        }
                    } else {
                        (parts.join("."), None)
                    }
                }
                Expr::Field {
                    obj, name: method, ..
                } => {
                    // Expr::Field callee — rare since parser consumes ident chains as Path.
                    // Func-typed struct field: value call via the sentinel
                    // (same route as the Path arms above).
                    if self.is_func_field_callee(callee, names) {
                        (Self::FUNC_FIELD_CNAME.to_string(), None)
                    } else {
                        let zzty: Option<zz_checker::Type> = self
                            .ty_at(names, obj.span())
                            .cloned()
                            .or_else(|| self.infer_expr_type(obj, names));
                        match zzty {
                            Some(zz_checker::Type::Enum(ename, _)) => {
                                // Enum values erase to boxed objects: methods
                                // take the boxed receiver (same convention as
                                // boxed structs — no `&` unboxed form).
                                let target = format!("{ename}.{method}");
                                if self.reachable_funcs.contains(&target)
                                    || self.tp.funcs.contains_key(&target)
                                {
                                    (target, Some(*obj.clone()))
                                } else if let Some((ns, _)) = ename.rsplit_once('.') {
                                    let target = format!("{ns}.{method}");
                                    if self.reachable_funcs.contains(&target)
                                        || self.tp.funcs.contains_key(&target)
                                    {
                                        (target, Some(*obj.clone()))
                                    } else {
                                        (method.clone(), None)
                                    }
                                } else {
                                    (method.clone(), None)
                                }
                            }
                            Some(zz_checker::Type::Struct(sname, _)) => {
                                // Impl methods keep the direct-form convention
                                // (struct-pointer receiver); promotion included
                                // for embedded methods. The receiver is kept so
                                // the impl call site can pass `&recv` — including
                                // non-Ident receivers like `arr[0]` (boxed at
                                // runtime, unboxed into a temp at the call site).
                                if let Some((target, _)) = self.struct_method_target(&sname, method)
                                {
                                    (target, Some(*obj.clone()))
                                } else {
                                    // Free function on a non-Ident receiver
                                    // (`origin().bump()`, `arr[0].bump()`,
                                    // `Pt{..}.bump()`): resolve and KEEP the
                                    // receiver as first arg. Dropping it makes
                                    // the callee read args[0] out of bounds
                                    // (silent zeroed structs/segfaults).
                                    let receiver = *obj.clone();
                                    match self.field_free_target(method, Some(sname.as_str())) {
                                        Some(t) => (t, Some(receiver)),
                                        None => (method.clone(), None),
                                    }
                                }
                            }
                            // Canonical `sqlz.*`; `db.*` alias resolves to the
                            // same runtime fn via native_impl.
                            Some(zz_checker::Type::Db) => {
                                (format!("sqlz.{method}"), Some(*obj.clone()))
                            }
                            Some(zzty) => {
                                // Type-based namespace table. Must mirror the
                                // Path-callee arm above (TcpStream→net etc.):
                                // a missing entry drops Typed receivers into
                                // the free-function fallback, which resolves a
                                // receiver-less bare name — the wrapper then
                                // emits without the receiver (silent arg drop;
                                // observed as `f(...)? .method()` losing the
                                // receiver natively while the VM dispatches
                                // on the value).
                                let ns: &str = match zzty {
                                    zz_checker::Type::Array(_) => "vec",
                                    zz_checker::Type::Int => "int",
                                    zz_checker::Type::Str => "str",
                                    zz_checker::Type::Dict(_, _) => "dict",
                                    zz_checker::Type::Option(_) => "option",
                                    zz_checker::Type::Result(_, _) => "result",
                                    zz_checker::Type::Db => "sqlz",
                                    zz_checker::Type::TcpStream | zz_checker::Type::TcpListener => {
                                        "net"
                                    }
                                    zz_checker::Type::HttpServer
                                    | zz_checker::Type::Response
                                    | zz_checker::Type::HttpRequest => "http",
                                    zz_checker::Type::Json => "json",
                                    zz_checker::Type::Bytes => "bytes",
                                    zz_checker::Type::Chan => "chan",
                                    zz_checker::Type::Opaque(tag) => intern_tag(&tag),
                                    _ => "",
                                };
                                if !ns.is_empty() {
                                    (
                                        self.method_spelling(ns, method, args.len() + 1),
                                        Some(*obj.clone()),
                                    )
                                } else {
                                    // Unknown-type receiver (e.g. a span the
                                    // checker never recorded): still resolve a
                                    // free function and keep the receiver —
                                    // mirrors the VM's bare-callable rule.
                                    let receiver = *obj.clone();
                                    match self.field_free_target(method, None) {
                                        Some(t) => (t, Some(receiver)),
                                        None => (method.clone(), None),
                                    }
                                }
                            }
                            None => {
                                // No recorded receiver type at all: same
                                // free-function fallback with the receiver kept.
                                let receiver = *obj.clone();
                                match self.field_free_target(method, None) {
                                    Some(t) => (t, Some(receiver)),
                                    None => (method.clone(), None),
                                }
                            }
                        }
                    }
                }
                _ => return "zz_unit()".to_string(),
            }
        };

        // Peephole: `len(x)` where `x` is a variable bound to an array
        // literal folds to the literal's arity (straight-line code only).
        // This bypasses the runtime native call AND the boxed arithmetic,
        // so `sum = sum + len(arr)` lowers to `sum += 3` — matching what
        // Rust does for `[i, i+1, i+2].len()`. The literal construction is
        // still emitted (side effects preserved); pure scalar stores are
        // dead-code-eliminated by the C compiler.
        if args.len() == 1 {
            let is_len = matches!(
                cname.as_str(),
                "len" | "vec.len" | "std.vec.len" | "std.len"
            );
            if is_len {
                match &args[0] {
                    // `len([a(), 1])`: emit the literal construction so
                    // element side effects run; only the arity is constant.
                    Expr::Array { elems, .. } => {
                        let _ = self.emit_expr(&args[0], names, out);
                        return format!("zz_int({})", elems.len());
                    }
                    // `len(arr)`: reading a variable is side-effect free.
                    Expr::Ident { name, .. } => {
                        if let Some(n) = names.array_len(name.as_str()) {
                            return format!("zz_int({n})");
                        }
                        if let Some(n) = names.dict_len(name.as_str()) {
                            return format!("zz_int({n})");
                        }
                        // Flat array of unboxed structs: length is tracked in
                        // `name_len`, avoiding the `zz_len` native call.
                        if let Some(_sname) =
                            self.flat_array_from_ptr(names.lookup_type(name).unwrap_or(""))
                        {
                            let len_cid = names.lookup_or_name(&format!("{}_len", name));
                            return format!("zz_int({len_cid})");
                        }
                        // Flat array of scalars: length is tracked in
                        // `name_len`, avoiding the `zz_len` native call.
                        if let Some(_elem_ctype) =
                            self.scalar_array_from_ptr(names.lookup_type(name).unwrap_or(""))
                        {
                            let len_cid = names.lookup_or_name(&format!("{}_len", name));
                            return format!("zz_int({len_cid})");
                        }
                        // Flat row array: length tracked in `name_len`.
                        if names.lookup_type(name) == Some("zz_flat_row *") {
                            let len_cid = names.lookup_or_name(&format!("{}_len", name));
                            return format!("zz_int({len_cid})");
                        }
                    }
                    // `len(ns.arr)` for namespaced globals: same folds as
                    // the Ident arm above, using the joined name.
                    Expr::Path { parts, .. } => {
                        let joined = parts.join(".");
                        if let Some(n) = names.array_len(&joined) {
                            return format!("zz_int({n})");
                        }
                        if let Some(_sname) =
                            self.flat_array_from_ptr(names.lookup_type(&joined).unwrap_or(""))
                        {
                            let len_cid = names.lookup_or_name(&format!("{}_len", joined));
                            return format!("zz_int({len_cid})");
                        }
                        if let Some(_elem_ctype) =
                            self.scalar_array_from_ptr(names.lookup_type(&joined).unwrap_or(""))
                        {
                            let len_cid = names.lookup_or_name(&format!("{}_len", joined));
                            return format!("zz_int({len_cid})");
                        }
                        if names.lookup_type(&joined) == Some("zz_flat_row *") {
                            let len_cid = names.lookup_or_name(&format!("{}_len", joined));
                            return format!("zz_int({len_cid})");
                        }
                    }
                    _ => {}
                }
            }
        }
        // Any other call may mutate or retain its array arguments — drop
        // literal-length knowledge for every variable passed in (including
        // the method receiver, e.g. `arr.push(4)`). Same for index
        // forwarding (a store through the call would stale the texts).
        if let Some(Expr::Ident { name, .. }) = &method_receiver {
            names.invalidate_array_len(name);
            names.invalidate_dict_len(name);
            names.invalidate_stack_array_elems(name);
        }
        for a in args {
            match a {
                Expr::Ident { name, .. } => {
                    names.invalidate_array_len(name);
                    names.invalidate_dict_len(name);
                    names.invalidate_stack_array_elems(name);
                }
                Expr::Path { parts, .. } => {
                    let joined = parts.join(".");
                    names.invalidate_array_len(&joined);
                    names.invalidate_dict_len(&joined);
                    names.invalidate_stack_array_elems(&joined);
                }
                _ => {}
            }
        }

        // Build the ordered argument list, handling named args by reordering
        // them to match the function's parameter positions (mirrors the VM's
        // compile_reordered_args). When named args are present, we look up
        // the FuncSig and reorder all args accordingly.
        // `print`/`println` are variadic (#713): named values are ordinary
        // extra arguments, never reordered into a fixed parameter list.
        let variadic_print = matches!(cname.as_str(), "print" | "println");
        // Named args are rejected by the checker for print/println ("does not
        // take named arguments"), so they never reach this point. Keep
        // ordered_args to positional args only; named-arg chaining would be
        // dead code.
        let ordered_args: Vec<&Expr> = if variadic_print {
            args.iter().collect()
        } else {
            // Look up the function signature for slot-based arg ordering.
            // This handles both named args AND default values.
            let sig_info = self.tp.funcs.get(&cname);
            let has_named_or_defaults =
                !named.is_empty() || sig_info.is_some_and(|s| s.has_default.iter().any(|&d| d));
            if has_named_or_defaults {
                if let Some(sig) = sig_info {
                    let n = sig.params.len();
                    let mut slots: Vec<Option<&Expr>> = vec![None; n];
                    // Fill positional args by index
                    for (i, arg) in args.iter().enumerate() {
                        if i < n {
                            slots[i] = Some(arg);
                        }
                    }
                    // Fill named args by param name
                    for (name, val) in named {
                        if let Some(idx) = sig.params.iter().position(|(pn, _)| pn == &name.name) {
                            if slots[idx].is_none() {
                                slots[idx] = Some(val);
                            }
                        }
                    }
                    // Fill in default values for any remaining empty slots.
                    if sig.has_default.iter().any(|&d| d) {
                        if let Some(func_def) = self.find_func_def(&cname) {
                            for (i, slot) in slots.iter_mut().enumerate() {
                                if slot.is_none() {
                                    if let Some(param) = func_def.get(i) {
                                        if let Some(ref default_val) = param.default {
                                            *slot = Some(default_val.as_ref());
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Collect non-None slots in order
                    slots.into_iter().flatten().collect()
                } else {
                    args.iter().chain(named.iter().map(|(_, v)| v)).collect()
                }
            } else {
                args.iter().collect()
            }
        };

        // Variadic print/println: unshadowed calls with 0 or >=2 args
        // expand to `__zz_io_print_args([args...], " ", newline)` at the
        // call site, preserving space-separated output and zero-arg newline.
        // 1-arg calls keep going through the pure-ZZ body.
        //
        // Literal fast path: when all args are string literals, join them at
        // compile time and emit a single `zz_io_stdout_write(zz_str_static(..))`
        // instead of building an array and calling `__zz_io_print_args`.
        let is_variadic_print_call = matches!(cname.as_str(), "print" | "println")
            && (ordered_args.is_empty() || ordered_args.len() >= 2)
            && names.lookup(cname.as_str()).is_none();
        if is_variadic_print_call {
            let all_str_lits = ordered_args.iter().all(|a| matches!(a, Expr::Str { .. }));
            if all_str_lits {
                let is_println = cname == "println";
                let joined: String = ordered_args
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
                // Escape for C string literal using the shared helper (handles
                // all control characters via \\xNN hex escapes, not just \n \r \t).
                let escaped = Self::c_escape(&final_str);
                let result_var = names.fresh("__print_result");
                let call =
                    format!("zz_call_native1(zz_io_stdout_write, zz_str_static(\"{escaped}\"))");
                if *self.void_context.borrow() {
                    out.push_str(&format!("    {{ int _e = 0; {call}; }}\n"));
                    return "zz_unit()".to_string();
                } else {
                    // Declare the result outside the block so it remains in scope
                    // for the `return` statement below (GNU statement expressions
                    // are not portable to MSVC, so we hoist instead).
                    out.push_str(&format!("    zz_value {result_var};\n"));
                    out.push_str(&format!("    {{ int _e = 0; {result_var} = {call}; }}\n"));
                    return result_var.to_string();
                }
            }

            let is_println = cname == "println";
            let result_var = names.fresh("__print_result");
            let arr_var = names.fresh("__print_args");
            let ctor = match self.arena_for(callee.span()) {
                Some(arena) => {
                    format!("zz_array_new_arena_sized(&{arena}, {})", ordered_args.len())
                }
                None => "zz_array_new()".to_string(),
            };
            out.push_str(&format!("    zz_value {arr_var} = {ctor};\n"));
            for a in ordered_args {
                self.append_container_item(&arr_var, a, names, out);
            }
            let sep_var = names.fresh("__print_sep");
            out.push_str(&format!("    zz_value {sep_var} = zz_str_static(\" \");\n"));
            let nl_var = names.fresh("__print_nl");
            out.push_str(&format!(
                "    zz_value {nl_var} = zz_bool({});\n",
                if is_println { 1 } else { 0 }
            ));
            let call = format!("zz_call_native3(zz_io_print_args, {arr_var}, {sep_var}, {nl_var})");
            if *self.void_context.borrow() {
                out.push_str(&format!(
                    "    {{ int _e = 0; {call}; zz_release(&{arr_var}); zz_release(&{sep_var}); zz_release(&{nl_var}); }}\n"
                ));
                return "zz_unit()".to_string();
            } else {
                // Declare the result outside the block so it remains in scope
                // for the `return` statement below (GNU statement expressions
                // are not portable to MSVC, so we hoist instead).
                out.push_str(&format!("    zz_value {result_var};\n"));
                out.push_str(&format!(
                    "    {{ int _e = 0; {result_var} = {call}; zz_release(&{arr_var}); zz_release(&{sep_var}); zz_release(&{nl_var}); }}\n"
                ));
                return result_var.to_string();
            }
        }

        // Single-argument fast path: `print(v)`/`println(v)` call
        // `__zz_io_print_one`/`__zz_io_println_one` directly, skipping the
        // pure-ZZ body's generic instantiation and the intermediate
        // `Value::Str`.
        let is_one_arg_print_call = matches!(cname.as_str(), "print" | "println")
            && ordered_args.len() == 1
            && names.lookup(cname.as_str()).is_none();
        if is_one_arg_print_call {
            let is_println = cname == "println";
            let arg = &ordered_args[0];
            // Save and clear void_context while emitting the argument — its
            // return value is consumed by println/print, so an argument like
            // vec.push must lower to the copy-on-write zz_vec_push (not the
            // in-place zz_vec_append). Restore so println's own
            // statement/expression decision below is unchanged.
            let saved_void = *self.void_context.borrow();
            *self.void_context.borrow_mut() = false;
            let emitted = self.emit_expr(arg, names, out);
            *self.void_context.borrow_mut() = saved_void;
            let boxed = box_scalar_operand(arg, names, &emitted);
            // Box struct arguments to zz_value for the native call (structs
            // are not boxed by box_scalar_operand).
            let boxed = self.box_struct_operand(arg, boxed, &emitted, names, out);
            let native_name = if is_println {
                "zz_io_println_one"
            } else {
                "zz_io_print_one"
            };
            let call = format!("zz_call_native1({native_name}, {boxed})");
            if *self.void_context.borrow() {
                out.push_str(&format!("    {{ int _e = 0; {call}; }}\n"));
                return "zz_unit()".to_string();
            } else {
                let result_var = names.fresh("__print_one_result");
                out.push_str(&format!("    zz_value {result_var};\n"));
                out.push_str(&format!("    {{ int _e = 0; {result_var} = {call}; }}\n"));
                return result_var.to_string();
            }
        }

        // `input(prompt)` — call-site expansion of the pure-ZZ
        // io/input.zz body: `__zz_io_stdout_write(prompt)` +
        // `__zz_io_stdout_flush()` + `__zz_io_stdin_read_line()` with
        // `.err(_) => ""`. Bare single-TU builds link no stdlib bodies,
        // so — like `print`/`println` — the builtin expands at the call
        // site instead of calling `zz_fn_input`. The flush lands before
        // the blocking read, so prompts reach the TTY while the process
        // still waits on stdin.
        if cname == "input" && ordered_args.len() == 1 && names.lookup("input").is_none() {
            let prompt = &ordered_args[0];
            let emitted = self.emit_expr(prompt, names, out);
            let boxed = box_scalar_operand(prompt, names, &emitted);
            // Box struct arguments to zz_value for the native call (structs
            // are not boxed by box_scalar_operand).
            let boxed = self.box_struct_operand(prompt, boxed, &emitted, names, out);
            out.push_str(&format!(
                "    {{ int _e = 0; zz_call_native1(zz_io_stdout_write, {boxed}); }}\n"
            ));
            out.push_str("    { int _e = 0; zz_call_native0(zz_io_stdout_flush); }\n");
            // `.ok(s) => s, .err(_) => ""` is exactly `unwrap_or("")`.
            let read = "zz_call_native2(zz_result_unwrap_or, zz_call_native0(zz_io_stdin_read_line), zz_str_static(\"\"))";
            if *self.void_context.borrow() {
                // The VM still consumes the line in statement position;
                // keep the read so stdin advances identically.
                out.push_str(&format!("    {{ int _e = 0; {read}; }}\n"));
                return "zz_unit()".to_string();
            }
            return read.to_string();
        }

        // Plugin `extern "C"` call: direct C invocation with unboxed
        // scalars, bypassing the zz_value calling convention. Only for
        // bare-name calls (externs have no receivers); anything
        // unsupported degrades to `zz_unit()` inside.
        if method_receiver.is_none() {
            if let Some(sig) = self.tp.funcs.get(&cname).cloned() {
                if sig.is_extern {
                    return self.emit_extern_call(&cname, &sig, &ordered_args, names, out);
                }
            }
        }

        let mut arg_items: Vec<String> = Vec::new();
        // `len(s.f)` without the getter's retain (see `zz_len_field`):
        // runs before arg emission so the field is never cloned.
        if cname == "len"
            && method_receiver.is_none()
            && named.is_empty()
            && ordered_args.len() == 1
        {
            if let Some(len_c) = self.try_emit_len_field(ordered_args[0], names) {
                return len_c;
            }
        }
        // sqlz early-out: sqlz.query/sqlz.exec (+ db.* alias, + pg.* free
        // form) lower via emit_db_call, which needs the raw Exprs (Fmt
        // split into template + binds). Runs BEFORE the generic
        // receiver/arg loops below, which would otherwise concatenate
        // the Fmt into a single string.
        // NOTE: ordered_args holds ONLY user args ([sql] in method form);
        // the receiver is separate in method_receiver. Free-form static
        // calls (`sqlz.query(db, sql)`, `pg.query(db, sql)`) carry the
        // handle as the first user arg — emit_db_call splits it off.
        // Both are passed explicitly.
        if matches!(
            cname.as_str(),
            "sqlz.query" | "std.sqlz.query" | "pg.query" | "std.sqlz.postgres.query"
        ) || matches!(
            cname.as_str(),
            "sqlz.exec" | "std.sqlz.exec" | "pg.exec" | "std.sqlz.postgres.exec"
        ) {
            return self.emit_db_call(&cname, method_receiver.as_ref(), ordered_args, names, out);
        }
        // ── sqlz.transaction / db.transaction inlining ────────────────────
        // The closure-based transaction cannot go through the normal native
        // path (closures have no C function pointer).  Instead we inline the
        // closure body between BEGIN / COMMIT / ROLLBACK directly, binding
        // the closure parameter (typically `tx`) to the same db handle.
        if matches!(cname.as_str(), "sqlz.transaction" | "std.sqlz.transaction") {
            if let Some(Expr::Closure { params, body, .. }) = args.last() {
                // Emit the db handle — for the method form
                // `db.transaction(|tx| {...})` the receiver IS the db;
                // for the static form `sqlz.transaction(db, |tx| {...})`
                // it's the first user arg.
                let db_val = if let Some(ref recv) = method_receiver {
                    self.emit_expr(recv, names, out)
                } else if let Some(first) = ordered_args.first() {
                    self.emit_expr(first, names, out)
                } else {
                    return "zz_unit()".to_string();
                };
                // Bind the closure parameter (e.g. `tx`) to the db handle.
                // The body is emitted as a standalone wrapper function (via
                // emit_closure_parts) so that `return` inside it returns from
                // the wrapper, not from the enclosing function.  The body used
                // to be textually inlined, which made `return` escape to the
                // caller and silently skip the COMMIT/ROLLBACK below.
                let (fname, cap_arr, _kind_arr, _size_arr, ncaps, _green) =
                    self.emit_closure_parts(params, body, names, out, false);
                // BEGIN.
                out.push_str(&format!(
                    "    zz_tx_reset_error();\n\
                     {{ int _txerr = 0; \
                     zz_db_exec_raw({db_val}, \"BEGIN\", NULL, 0, &_txerr); }}\n"
                ));
                // Run the closure body: args[0] is the db handle bound to `tx`.
                let tx_args = names.fresh("_tx_args");
                out.push_str(&format!("    zz_value {tx_args}[] = {{{db_val}}};\n"));
                let body_result = names.fresh("_tx_body");
                out.push_str(&format!(
                    "    zz_value {body_result} = {fname}({tx_args}, 1, {cap_arr}, {ncaps});\n"
                ));
                // COMMIT or ROLLBACK based on the error flag.
                let tx_result = names.fresh("_tx_result");
                out.push_str(&format!(
                    "    zz_value {tx_result};\n\
                     if (zz_tx_has_error()) {{\n\
                     {{ int _txerr = 0; \
                     zz_db_exec_raw({db_val}, \"ROLLBACK\", NULL, 0, &_txerr); }}\n\
                     {tx_result} = zz_variant_err(zz_str_static(\"transaction failed\"));\n\
                     }} else {{\n\
                     {{ int _txerr = 0; \
                     zz_db_exec_raw({db_val}, \"COMMIT\", NULL, 0, &_txerr); }}\n\
                     {tx_result} = zz_variant_ok({body_result});\n\
                     }}\n"
                ));
                return tx_result;
            }
            // Fallback: not a closure argument — let it fall through to zz_unit().
        }
        // ── task.spawn closure-literal fast path ─────────────────────────
        // `task.spawn(|...| ...)` builds the worker-owned closure rep
        // directly from the capture arrays (`zz_spawn_ex`), skipping the
        // intermediate call-site rep (one malloc + a full make/dup layer
        // per spawn — the allocator traffic that dominated spawn bursts).
        // A namespace-qualified std call like `json.len(j)` is recorded as a
        // method call on the `json` namespace head, but `json` is not a value
        // — it is a std module. Lower it as `std.json.len(j)` (no receiver),
        // matching the checker's ungated `json.len` → `std.json.len`
        // resolution. Only fires when the receiver head is not a local binding
        // (locals shadow std namespaces) and the qualified native exists.
        if let Some(Expr::Ident { name, .. }) = &method_receiver {
            if names.lookup(name).is_none() && native_impl(&format!("std.{name}.{cname}")).is_some()
            {
                cname = format!("std.{name}.{cname}");
                method_receiver = None;
            }
        }
        // A method call on a value of a stdlib type whose receiver is not a
        // namespace Ident (e.g. `"  x ".to_lower()`): resolve the method to
        // the qualified std native (`std.str.to_lower`) so it uses the direct
        // C twin (`zz_str_lower`) instead of the undefined `zz_fn_*` wrapper.
        // The receiver is kept as the first argument.
        if method_receiver.is_some() && !cname.contains('.') {
            let recv_ns = method_receiver.as_ref().and_then(|e| match e {
                Expr::Str { .. } => Some("str"),
                _ => None,
            });
            if let Some(ns) = recv_ns {
                let qualified = format!("std.{ns}.{cname}");
                if native_impl(&qualified).is_some() {
                    cname = qualified;
                }
            }
        }

        // Gated on the real stdlib spawn: receiver-free, arity 1, resolving
        // to the `zz_spawn` runtime fn. User methods named `spawn`, named
        // args, and non-literal closures keep the general path (identical
        // isolation semantics either way).
        if method_receiver.is_none()
            && named.is_empty()
            && args.len() == 1
            && matches!(native_impl(&cname), Some("zz_spawn"))
        {
            if let Some(Expr::Closure { params, body, .. }) = args.last() {
                let (fname, cap_arr, kind_arr, size_arr, n, green) =
                    self.emit_closure_parts(params, body, names, out, true);
                let g = if green { "1" } else { "0" };
                return format!(
                    "zz_call_native_spawn({fname}, {cap_arr}, {kind_arr}, {size_arr}, {n}, {g})"
                );
            }
        }
        // Clone the method receiver up front; we may need it again in the
        // impl-method call-site branch (which needs the original Expr
        // to emit the unboxed-struct address).
        let method_receiver_for_call = method_receiver.clone();
        // If this is a method call, emit and insert the receiver as first arg.
        // For impl methods, the receiver is the unboxed struct (passed by
        // pointer to the callee), so we DO NOT box it. For other method
        // calls (e.g. vec.push, str.contains), the receiver is a
        // refcounted `zz_value` and IS boxed via `zz_clone`.
        // Detect struct receivers by checking the local's C type in NameCtx.
        let recv_is_struct = match method_receiver.as_ref() {
            Some(Expr::Ident { name, .. }) => names
                .lookup_type(name)
                .map(|t| t.starts_with("zz_struct_"))
                .unwrap_or(false),
            // Promoted receiver (`u.Base` for `u.area()`): a path whose
            // leaf resolves to an unboxed struct type.
            Some(Expr::Path { parts, .. }) if parts.len() >= 2 => names
                .lookup_type(&parts[0])
                .and_then(|bt| {
                    self.unmangled_struct_name(bt).and_then(|root| {
                        self.resolve_access_chain(&root, &parts[1..])
                            .map(|(_, leaf)| leaf.starts_with("zz_struct_"))
                    })
                })
                .unwrap_or(false),
            _ => false,
        };
        if let Some(ref recv) = method_receiver {
            // Borrowed-receiver fast path: zz_vec_push/zz_vec_append
            // never retain, release, or store the receiver array itself
            // (push dups elements internally; append mutates in place),
            // so the atomic retain that Ident emission adds is pure
            // overhead in tight push loops. Pass plain Ident receivers
            // borrowed; complex receivers already come out uncloned.
            //
            // zz_vec_insert/zz_vec_pop/zz_vec_remove borrow only in void
            // context: emit_expr already retains an Ident receiver once, and
            // the expression path must keep exactly that single share (a
            // zz_clone wrap would double it). In void context the write-back
            // stores the in-place result, so borrowing lets the C twin see
            // refs == 1 and mutate without a copy.
            // Resolve the native impl under both the bare spelling (`vec.push`)
            // and the canonical `std.` spelling (`std.vec.push`); the runtime
            // table only registers the qualified form, so a bare lookup misses
            // and statement-position pushes fall through to the cloning path,
            // silently dropping the mutation.
            let std_cname = format!("std.{cname}");
            let recv_impl = native_impl(&cname).or_else(|| native_impl(&std_cname));
            let is_ident_recv = matches!(recv, Expr::Ident { .. });
            let borrow_recv =
                matches!(recv_impl, Some("zz_vec_push") | Some("zz_vec_append")) && is_ident_recv;
            let borrow_void_only = matches!(
                recv_impl,
                Some("zz_vec_insert") | Some("zz_vec_pop") | Some("zz_vec_remove")
            ) && is_ident_recv;
            // In expression context (result used), clone the receiver so
            // `zz_vec_push` sees refs > 1 and dups (copy-on-write), leaving
            // the original array untouched — preserving ZZ value semantics
            // (`let c = a.push(x)` must not mutate `a`). In void context
            // (statement position), borrow the receiver directly so
            // `zz_vec_push` sees refs == 1 and mutates in place (no copy).
            let clone_recv = !borrow_recv || *self.void_context.borrow();
            let recv_val = if borrow_recv && !clone_recv {
                // Expression context: clone the receiver before passing.
                // zz_vec_push will see refs >= 2 and take the COW path.
                let emitted = self.emit_expr(recv, names, out);
                format!("zz_clone({emitted})")
            } else if borrow_recv {
                if let Expr::Ident { name, .. } = recv {
                    names
                        .lookup(name)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| self.emit_expr(recv, names, out))
                } else {
                    self.emit_expr(recv, names, out)
                }
            } else if borrow_void_only && *self.void_context.borrow() {
                // Void context: borrow the receiver so `zz_vec_insert`
                // sees refs == 1 and mutates in place; the write-back
                // stores the same handle back.
                if let Expr::Ident { name, .. } = recv {
                    names
                        .lookup(name)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| self.emit_expr(recv, names, out))
                } else {
                    self.emit_expr(recv, names, out)
                }
            } else {
                self.emit_expr(recv, names, out)
            };
            // Flat-array push: `arr.push(x)` where `arr` is a contiguous buffer
            // of unboxed structs — append inline instead of the boxed
            // `zz_vec_push` native (avoids zz_value boxing per element).
            // Handles both `arr.push(x)` (Ident receiver) and
            // `ns.arr.push(x)` (Path receiver for namespaced globals).
            // Flat-array push mutates the receiver in place, so it is only
            // sound in void (statement) context. In expression context
            // (`c := arr.push(x)`) the original must stay untouched and a
            // copy-on-write array returned — that path goes through
            // `zz_vec_push` below instead.
            if borrow_recv && *self.void_context.borrow() {
                let (recv_name, recv_type) = match recv {
                    Expr::Ident { name, .. } => {
                        let ctype = names.lookup_type(name.as_str()).unwrap_or("");
                        (name.clone(), ctype.to_string())
                    }
                    Expr::Path { parts, .. } if parts.len() == 2 => {
                        let joined = parts.join(".");
                        let ctype = names.lookup_type(&joined).unwrap_or("");
                        (joined, ctype.to_string())
                    }
                    _ => (String::new(), String::new()),
                };
                if !recv_name.is_empty() && Self::is_flat_array_ctype(&recv_type) {
                    let Some(arg) = args.first() else {
                        return "zz_unit()".to_string();
                    };
                    let cid = names
                        .lookup(&recv_name)
                        .map(str::to_string)
                        .unwrap_or_else(|| recv_name.clone());
                    if self.emit_flat_push(&cid, &recv_name, &recv_type, arg, names, out) {
                        return "zz_unit()".to_string();
                    }
                }
            }
            if recv_is_struct && self.is_impl_method(&cname) {
                arg_items.push(recv_val);
            } else if let Some(sname) = self.struct_box_name(recv, names) {
                // Free-function / native method syntax on an unboxed struct
                // (`p.bump()` → `bump(p)`): regular funcs and natives take
                // boxed `zz_value` args, so the raw C struct must be boxed
                // into a runtime object — exactly like `struct_box_for_arg`
                // does for positional struct params. `box_raw_struct` reuses
                // the already-emitted raw value (pure for Ident/Path/Field
                // roots) with no re-emission.
                arg_items.push(self.box_raw_struct(&sname, &recv_val, names, out));
            } else if recv_is_struct {
                // Defensive: unboxed receiver where `struct_box_name` missed
                // (should not happen for Ident/Path). Push raw so a shape
                // mismatch surfaces as a loud C type error, never a silent
                // arg drop.
                arg_items.push(recv_val);
            } else {
                // The callee's receiver slot is always a boxed `zz_value`.
                // A bare scalar receiver (e.g. an `int` module global
                // `x.double()`) emits as a raw `int64_t`/`double`/`bool`,
                // which must be boxed or the generated C hands a raw scalar
                // where `zz_value *args` expects an object (wrong output,
                // silently). Resolve the receiver's C type so `auto_box`
                // wraps it; composite receivers are already `zz_value`.
                //
                // Flat variable-mode enum receivers (`zz_enum_X` structs)
                // also need boxing via a runtime tag switch before being
                // passed as `self` to boxed methods.
                let recv_ctype: Option<String> = match recv {
                    Expr::Ident { name, .. } => names.lookup_type(name).map(str::to_string),
                    Expr::Path { parts, .. } if parts.len() == 1 => {
                        names.lookup_type(&parts[0]).map(str::to_string)
                    }
                    _ => None,
                };
                if let Some(ctype) = &recv_ctype {
                    if ctype.starts_with("zz_enum_") {
                        // Flat variable-mode enum: find the canonical enum key
                        // by matching the mangled C type name, then box via
                        // a runtime tag switch.
                        if let Some(ename) = self
                            .tp
                            .enums
                            .keys()
                            .find(|k| format!("zz_enum_{}", mangle(k)) == *ctype)
                        {
                            arg_items.push(self.box_enum_value(&recv_val, ename, names, out));
                        } else {
                            // Should not happen: ctype came from lookup_type
                            // which only returns known types.
                            let boxed = auto_box(&recv_val, recv_ctype.as_deref());
                            arg_items.push(boxed);
                        }
                    } else {
                        let boxed = auto_box(&recv_val, recv_ctype.as_deref());
                        arg_items.push(boxed);
                    }
                } else {
                    let boxed = auto_box(&recv_val, recv_ctype.as_deref());
                    arg_items.push(boxed);
                }
            }
        }
        // Save and clear void_context while emitting arguments — argument
        // return values are always consumed, so the optimization that swaps
        // vec.push → vec.append (in-place mutation) must not apply here.
        let saved_void = *self.void_context.borrow();
        *self.void_context.borrow_mut() = false;
        // Unboxed-struct params of the callee (free functions taking a
        // struct first are NOT impl methods): the emitted arg is a raw C
        // struct and must be boxed into a runtime object. Positional: slot
        // i of ordered_args matches sig param i (named args already
        // reordered above); the method receiver (if any) lives outside
        // `ordered_args`. Whenever a receiver is present, explicit arg `i`
        // maps to sig param `i+1` (param 0 is the receiver) — for impl
        // methods and non-impl callees alike, since the impl emission path
        // also passes `self` separately (`skip(1)` below).
        let recv_shift = usize::from(method_receiver.is_some());
        let struct_box_for_arg: Vec<Option<String>> = match self.tp.funcs.get(&cname) {
            Some(sig) => ordered_args
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    sig.params.get(i + recv_shift).and_then(|(_, t)| match t {
                        zz_checker::Type::Struct(s, _) if self.is_unboxed_struct(s) => {
                            Some(s.clone())
                        }
                        _ => None,
                    })
                })
                .collect(),
            None => vec![None; ordered_args.len()],
        };
        // Natives borrow their arguments (they never retain or release
        // them), so pass Ident arguments bare instead of zz_clone — a clone
        // would bump the refcount with nothing to drop it, leaking the share.
        // Module globals are Paths and take the same rule (see the Path arm
        // of emit_expr_inner).
        let std_name = format!("std.{cname}");
        let is_native_call = self.reachable_natives.contains(&cname)
            || self.reachable_natives.contains(&std_name)
            || native_supported(&cname);
        self.native_call_args.set(is_native_call);
        let _guard = NativeCallArgsGuard {
            cell: &self.native_call_args,
        };
        // `zz_vec_append` adopts a `ZZ_MUTABLE_STR` builder without cloning,
        // so f-string builders passed as arguments can skip freeze+clone+release.
        // In void context, `zz_vec_push` is routed to `zz_vec_append` (line ~4526),
        // so check both spellings.
        let impl_name_for_cname = native_impl(&cname);
        let is_zz_vec_append = is_native_call
            && ((impl_name_for_cname == Some("zz_vec_append"))
                || ((impl_name_for_cname == Some("zz_vec_push")) && saved_void));
        self.adopt_arg.set(is_zz_vec_append);
        let _guard2 = AdoptArgGuard {
            cell: &self.adopt_arg,
        };
        for (arg_idx, a) in ordered_args.iter().enumerate() {
            if let Some(sname) = struct_box_for_arg.get(arg_idx).and_then(|o| o.clone()) {
                // Escape-analysis borrow (#383): when the callee provably
                // never lets this parameter outlive the call AND the
                // argument is already a boxed value, skip the defensive
                // deep-copy box and pass through to the normal (borrowed)
                // path below. Guarded to callee names needing no
                // owned-fallback resolution, so this key matches the call
                // site's mask lookup.
                let no_fallback = cname.contains('.')
                    || self.reachable_funcs.contains(&cname)
                    || self.tp.funcs.contains_key(&cname);
                if !self.green_active()
                    && method_receiver.is_none()
                    && no_fallback
                    && named.is_empty()
                    && Self::arg_is_boxed(a, names)
                    && Self::param_is_readonly(&self.readonly_params, &cname, arg_idx)
                {
                    // fall through to normal emission (borrowed below)
                } else {
                    arg_items.push(self.emit_boxed_value(&sname, a, names, out));
                    continue;
                }
            }
            let emitted = self.emit_expr(a, names, out);
            // Variable-mode enum construction: `emitted` is a flat
            // tagged-union (`zz_enum_<mangled>`). Box it into a `zz_value`
            // ObjectValue so the callee (which takes boxed args) receives
            // the same `Object` shape the VM builds.
            if let Some((ename, evariant)) = self.enum_box_name(a, names) {
                arg_items.push(self.box_enum_operand(&ename, &evariant, &emitted, names, out));
                continue;
            }
            // Variable-mode enum value passed by reference (a local / field /
            // other non-construction expression of flat enum type): box it at
            // the `zz_value` boundary via a runtime tag switch, so the callee
            // receives the same Object shape the VM builds.
            let arg_enum = self.enum_arg_type(a, names);
            if let Some(ename) = arg_enum {
                arg_items.push(self.box_enum_value(&emitted, &ename, names, out));
                continue;
            }
            // Display builtins (`println`, `print`, `str`, ...) render
            // unboxed structs through their generated `debug_string`
            // function (a raw C struct is not a `zz_value`).
            if Self::is_display_builtin(&cname) {
                if let Some(sname) = self.unboxed_struct_of_expr(a, names) {
                    arg_items.push(self.stringify_struct_value(&sname, emitted, names, out));
                    continue;
                }
            }
            // Natives take boxed zz_value args without exception: wrap an
            // unboxed struct argument into a runtime object. Generic
            // natives (`vec.push(arr, Pt {...})`) miss this because their
            // signatures name `T`, not the struct — without the wrap the
            // raw C struct hits a zz_value parameter (native-only C type
            // error; the VM boxes everything). User functions keep the
            // sig-driven paths above and below (raw unboxed params).
            {
                let std_name = format!("std.{cname}");
                let is_native = self.reachable_natives.contains(&cname)
                    || self.reachable_natives.contains(&std_name)
                    || native_supported(&cname);
                if is_native {
                    if let Some(sname) = self.struct_box_name(a, names) {
                        arg_items.push(self.emit_boxed_value(&sname, a, names, out));
                        continue;
                    }
                }
            }
            // Auto-box if this argument is a scalar variable or struct field
            let mut boxed = if let Expr::Ident { name, .. } = a {
                let name_str = name.clone();
                // Flat (unboxed) array locals are raw C pointers (int64_t *),
                // not zz_value. When passed to a function expecting a zz_value
                // argument, wrap them via zz_array_wrap_raw_int so the callee
                // receives a proper boxed array. Emit the wrap as a statement
                // before the call expression.
                if names.flat_locals.contains(&name_str) {
                    let ptr_expr = emitted.clone();
                    let len_cid = names
                        .lookup(&(name_str.clone() + "_len"))
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| name_str.clone() + "_len");
                    let tmp = names.fresh("_arr_tmp");
                    out.push_str(&format!(
                        "    zz_value {tmp} = zz_array_wrap_raw_int({ptr_expr}, {len_cid});\n"
                    ));
                    tmp
                } else {
                    auto_box(&emitted, names.lookup_type(&name_str))
                }
            } else if let Expr::Path { parts, .. } = a {
                let joined = parts.join(".");
                // First try direct lookup (e.g., a local variable named "p.x")
                let direct_type = names.lookup_type(&joined);
                if direct_type.is_some() {
                    auto_box(&emitted, direct_type)
                } else if parts.len() == 2 {
                    // Struct field access: parts[0] is the base, parts[1] is the field
                    if let Some(base_type) = names.lookup_type(&parts[0]) {
                        if let Some(field_type) = self.field_type_from_struct(base_type, &parts[1])
                        {
                            auto_box(&emitted, Some(field_type))
                        } else {
                            emitted
                        }
                    } else {
                        emitted
                    }
                } else if parts.len() >= 3 {
                    // Nested struct field: e.g., r.origin.x
                    self.auto_box_nested_field(parts, names, &emitted)
                } else {
                    emitted
                }
            } else if let Expr::Paren { expr, .. } = a {
                // Handle parentheses by looking at the inner expression.
                let inner = expr.as_ref();
                let emitted_inner = self.emit_expr(inner, names, out);
                let boxed = if let Expr::Ident { name, .. } = inner {
                    auto_box(&emitted_inner, names.lookup_type(name))
                } else if let Expr::Path { parts, .. } = inner {
                    let joined = parts.join(".");
                    let direct_type = names.lookup_type(&joined);
                    if direct_type.is_some() {
                        auto_box(&emitted_inner, direct_type)
                    } else if parts.len() == 2 {
                        if let Some(base_type) = names.lookup_type(&parts[0]) {
                            if let Some(field_type) =
                                self.field_type_from_struct(base_type, &parts[1])
                            {
                                auto_box(&emitted_inner, Some(field_type))
                            } else {
                                emitted_inner
                            }
                        } else {
                            emitted_inner
                        }
                    } else if parts.len() >= 3 {
                        self.auto_box_nested_field(parts, names, &emitted_inner)
                    } else {
                        emitted_inner
                    }
                } else if let Expr::Binary { .. } = inner {
                    let val_is_unboxed = emitted_inner.starts_with("(int64_t)(")
                        || emitted_inner.starts_with("(double)(")
                        || emitted_inner.starts_with("(bool)(");
                    let boxed = if val_is_unboxed {
                        // Determine the box type from the emitted cast.
                        if emitted_inner.starts_with("(double)(") {
                            format!("zz_float({emitted_inner})")
                        } else {
                            format!("zz_int({emitted_inner})")
                        }
                    } else {
                        // Already a zz_value. Every user-function argument
                        // carries its own share: the callee releases it via
                        // `cleanup(zz_release)`, so the caller must retain a
                        // clone here (borrow-passing would make the callee
                        // drop a share it does not own).
                        if let Expr::Ident { name, .. } = inner {
                            if let Some(_ty) = names.lookup_type(name) {
                                format!("zz_clone({emitted_inner})")
                            } else {
                                emitted_inner
                            }
                        } else {
                            emitted_inner
                        }
                    };
                    boxed
                } else {
                    emitted_inner
                };
                boxed
            } else if let Expr::Binary { .. } = a {
                // Binary op: result is unboxed only if the emitted C
                // expression starts with `(int64_t)(` or `(double)(`.
                // Otherwise it's already a zz_value.
                let val_is_unboxed = emitted.starts_with("(int64_t)(")
                    || emitted.starts_with("(double)(")
                    || emitted.starts_with("(bool)(");
                let boxed = if val_is_unboxed {
                    // Determine the box type from the emitted cast.
                    if emitted.starts_with("(double)(") {
                        format!("zz_float({emitted})")
                    } else {
                        format!("zz_int({emitted})")
                    }
                } else {
                    // Already a zz_value — but we may need to clone it
                    // if it's a reference-counted type.
                    if let Expr::Ident { name, .. } = a {
                        // If the variable is a refcounted type, clone it.
                        if let Some(_ty) = names.lookup_type(name) {
                            format!("zz_clone({emitted})")
                        } else {
                            emitted
                        }
                    } else {
                        emitted
                    }
                };
                boxed
            } else if let Expr::Field { obj, name, .. } = a {
                // Nested field access (e.g., r.origin.x) produces a raw C
                // scalar that must be boxed for function calls.
                // Derive field type from the parent object's struct type.
                let ctype = self.ty_at(names, obj.span()).and_then(|ot| {
                    if let zz_checker::Type::Struct(sname, _) = ot {
                        if let Some(sig) = self.tp.structs.get(sname) {
                            if let Some((_, ft)) = sig.fields.iter().find(|(n, _)| n == name) {
                                return Some(self.type_to_c(ft));
                            }
                        }
                    }
                    None
                });
                auto_box(&emitted, ctype.as_deref())
            } else {
                // Anything else (notably calls): box raw scalars. Plain
                // calls historically emitted boxed `zz_value`s, but calls
                // to scalar-specialized functions emit raw C scalars
                // (`(int64_t)cf_u(...)`) that native `zz_value` params
                // would reject. `box_scalar_operand` passes boxed
                // emissions through unchanged.
                box_scalar_operand(a, names, &emitted)
            };
            // Coercion: if the checker recorded an Int→Float coercion for this
            // argument, widen the emitted value in place. `zz_float_widen`
            // returns a bare ZZ_FLOAT (never an option) — coercion can't fail.
            if let Some(zz_checker::Resolution::Coercion { .. }) =
                self.tp.resolution(a.node_id()).cloned()
            {
                boxed = format!("zz_float_widen({boxed})");
            }
            arg_items.push(boxed);
        }
        // Restore void_context after argument emission.
        *self.void_context.borrow_mut() = saved_void;

        // Only lower natives that survived DCE reachability AND have a C
        // runtime implementation.
        let cname_for_native = cname.clone();

        // `range(...)` has variable arity (1..=3); pad to 3 args for the
        // fixed-arity runtime constructor and materialize to an int array.
        if cname_for_native == "range" {
            let mut intof = |e: &Expr| {
                let v = self.emit_expr(e, names, out);
                box_scalar_operand(e, names, &v)
            };
            return match args.len() {
                1 => format!(
                    "zz_call_native3(zz_range3, zz_int(0), {}, zz_int(1))",
                    intof(&args[0])
                ),
                2 => format!(
                    "zz_call_native3(zz_range3, {}, {}, zz_int(1))",
                    intof(&args[0]),
                    intof(&args[1])
                ),
                3 => format!(
                    "zz_call_native3(zz_range3, {}, {}, {})",
                    intof(&args[0]),
                    intof(&args[1]),
                    intof(&args[2])
                ),
                _ => "zz_array_new()".to_string(),
            };
        }
        // Recognize namespace-qualified names from method dispatch
        // (e.g. `vec.map`) that have a C runtime impl even though
        // `reachable_natives` only tracks the bare name (`map`).
        let std_name = format!("std.{cname_for_native}");
        let is_native = self.reachable_natives.contains(&cname_for_native)
            || self.reachable_natives.contains(&std_name)
            || native_supported(&cname_for_native)
            || native_supported(&std_name);
        let native_rt = if is_native {
            // Embedded C runtime first, Rust staticlib second (Phase 1+).
            // Method dispatch and the callgraph record natives under their
            // bare spelling (`vec.len`, `str.contains`), while `c_impl`
            // registers them under the canonical `std.`-qualified spelling
            // (`std.vec.len`, `std.str.contains`). Try both so a bare
            // spelling resolves to its qualified C implementation.
            native_impl(&cname_for_native)
                .or_else(|| native_impl(&std_name))
                .or_else(|| ffi_impl(&cname_for_native))
        } else {
            None
        };
        if let Some(impl_name) = native_rt {
            // ── typeof(struct) — static classification ─────────────────────
            // Structs have no C-ABI representation (no zz_value tag), so the
            // generic native call would report "unknown". The lowerer knows
            // the static type; emit the display name (namespace stripped) to
            // mirror the VM's `ObjectValue::display_name`.
            if impl_name == "zz_typeof" && ordered_args.len() == 1 {
                if let Some(zz_checker::Type::Struct(sname, _)) =
                    self.ty_at(names, ordered_args[0].span())
                {
                    let display = sname.rsplit('.').next().unwrap_or(sname.as_str());
                    return format!("zz_str_static(\"{display}\")");
                }
            }
            // In void context (result discarded), use in-place mutation
            // instead of copy-on-write for vec.push.
            let effective_name = if *self.void_context.borrow() && impl_name == "zz_vec_push" {
                // Field receivers (`base.field.push(e)` as a statement)
                // cannot append in place: the receiver lowers to a field
                // *value* temp, so appending mutates the temp and the
                // result is lost (silent no-op, diverging from the VM
                // write-back). Route single-level Ident bases through the
                // take helper, which does get+push+set internally.
                // Deeper chains, captures, green bodies, and unboxed bases
                // keep the old shape (same as before this change).
                if let Some(take_expr) =
                    self.void_field_push_take(&method_receiver, &arg_items, names)
                {
                    return take_expr;
                }
                "zz_vec_append"
            } else {
                impl_name
            };
            // ── Flat-array push for function-form `vec.push(arr, x)` ─────────
            // Bypass zz_call_native2(zz_vec_push/append, ...) box/unbox
            // round-trip when the receiver is a contiguous flat buffer.
            // Emits an inline grow + store instead, avoiding zz_value boxing
            // of both the array and the element on every push. Only fires in
            // void context; expression-context calls fall through to the
            // boxed native call (which correctly returns the array).
            if *self.void_context.borrow()
                && matches!(effective_name, "zz_vec_push" | "zz_vec_append")
                && ordered_args.len() == 2
            {
                if let Some(Expr::Ident { name: arr_name, .. }) = ordered_args.first() {
                    let ctype_opt = names.lookup_type(arr_name).map(str::to_string);
                    if let Some(ctype) = ctype_opt {
                        if Self::is_flat_array_ctype(&ctype) {
                            if let Some(arg) = ordered_args.get(1) {
                                let cid = names
                                    .lookup(arr_name)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| arr_name.clone());
                                if self.emit_flat_push(&cid, arr_name, &ctype, arg, names, out) {
                                    return "zz_unit()".to_string();
                                }
                            }
                        }
                    }
                }
            }
            // Route-handler fast path: a 1-param closure literal that
            // never references its parameter registers under the `_fast`
            // twin, letting the socket server skip request-dict
            // construction. The handler is always the last user arg
            // (receiver excluded) across all five spellings.
            let effective_name: &str = match effective_name {
                "zz_http_route_get"
                | "zz_http_route_post"
                | "zz_http_route_put"
                | "zz_http_route_delete"
                | "zz_http_route" => {
                    let ignores = ordered_args.last().is_some_and(|h| match *h {
                        Expr::Closure {
                            ref params,
                            ref body,
                            ..
                        } => closure_ignores_param(params, body),
                        _ => false,
                    });
                    if ignores {
                        match effective_name {
                            "zz_http_route_get" => "zz_http_route_get_fast",
                            "zz_http_route_post" => "zz_http_route_post_fast",
                            "zz_http_route_put" => "zz_http_route_put_fast",
                            "zz_http_route_delete" => "zz_http_route_delete_fast",
                            _ => "zz_http_route_fast",
                        }
                    } else {
                        effective_name
                    }
                }
                _ => effective_name,
            };
            // Inline map/filter with simple scalar closures: apply the closure
            // body directly in an inline loop, avoiding the per-element indirect
            // closure call via zz_iter_map/zz_iter_filter. Only fires for
            // `map(items, |x: T| expr)` / `filter(items, |x: T| expr)` where x
            // is a scalar, the closure captures nothing, and the body is a
            // single expression.
            if let Some(inline) =
                self.try_emit_map_filter_inline(effective_name, &ordered_args, names, out)
            {
                return inline;
            }
            // Arena-aware str_cast inside loops: allocate result on arena
            // to avoid heap malloc for intermediate string conversions. Only
            // when the result is escape-classified non-escaping; an escaping
            // cast (e.g. `vec.push(arr, str(i))`) would only be copied to the
            // heap again by the store's heal, so allocate on the heap directly.
            // Inline int→string fast path: `str(int_expr)` with a raw int
            // operand builds the SSO string directly, without an out-of-line
            // cast call (hot in `for i in .. { arr.push(str(i)) }` loops).
            if effective_name == "zz_str_cast"
                && args.len() == 1
                && scalar_operand_type(&args[0], names) == Some("int64_t")
            {
                if let Some(raw) = scalar_operand_c(&args[0], names) {
                    return format!("zz_str_from_int_inl({raw})");
                }
            }
            if effective_name == "zz_str_cast" {
                if let Some(ref arena) = *self.current_loop_arena.borrow() {
                    if self.arena_for(call_span).is_some() {
                        let a = &arg_items[0];
                        return format!("zz_str_cast_arena({a}, &(int){{0}}, &{arena})");
                    }
                }
            }
            // `http.get/post/put/delete/respond/post_json` accept an omitted
            // trailing `headers` (checker `has_default`); `http.fetch`
            // accepts up to four omitted trailing options
            // (method/headers/body/timeout_ms). Pad like `range` above.
            if matches!(
                effective_name,
                "zz_http_get"
                    | "zz_http_post"
                    | "zz_http_put"
                    | "zz_http_delete"
                    | "zz_http_respond"
                    | "zz_http_post_json"
            ) {
                let full_arity = match effective_name {
                    "zz_http_get" | "zz_http_delete" => 2,
                    _ => 3,
                };
                if arg_items.len() + 1 == full_arity {
                    arg_items.push("zz_dict_new()".to_string());
                }
            }
            if effective_name == "zz_http_fetch" {
                // Signature: (url, method, headers, body, timeout_ms).
                while arg_items.len() < 5 {
                    let pad = match 5 - arg_items.len() {
                        4 => "zz_str_static(\"GET\")".to_string(),
                        3 => "zz_dict_new()".to_string(),
                        2 => "zz_str_static(\"\")".to_string(),
                        _ => "zz_int(30000)".to_string(),
                    };
                    arg_items.push(pad);
                }
            }
            if effective_name == "zz_http_fetch_insecure" {
                // Signature: (url, method, headers, body, timeout_ms).
                while arg_items.len() < 5 {
                    let pad = match 5 - arg_items.len() {
                        4 => "zz_str_static(\"GET\")".to_string(),
                        3 => "zz_dict_new()".to_string(),
                        2 => "zz_str_static(\"\")".to_string(),
                        _ => "zz_int(30000)".to_string(),
                    };
                    arg_items.push(pad);
                }
            }
            // Borrowed-arg fast path for proven read-only natives: `zz_len`
            // only inspects its input's tag/length and `zz_fs_write` /
            // `zz_fs_append` only read the data bytes during the call, so
            // passing the live local directly avoids a `zz_clone` temporary
            // that nothing would release (one leaked share per call — a
            // full 1MB per `len(big)` / `write(big)`). Mirrors the
            // index-receiver borrowed fast path above. Only exact
            // `zz_clone(barecid)` shapes are stripped (live C locals and
            // globals, which outlive the synchronous call); complex
            // temporaries keep their owned form.
            if matches!(
                effective_name,
                "zz_len"
                    | "zz_vec_len"
                    | "zz_fs_write"
                    | "zz_fs_append"
                    | "zz_db_query"
                    | "zz_db_exec"
                    | "zz_db_close"
                    // Pure-reader string predicates/counters: they only read
                    // the argument bytes and return a scalar, never retain.
                    | "zz_str_length"
                    | "zz_str_byte_len"
                    | "zz_str_contains"
                    | "zz_str_startswith"
                    | "zz_str_endswith"
                    | "zz_str_count"
                    | "zz_str_find"
                    | "zz_str_rfind"
            ) {
                for item in arg_items.iter_mut() {
                    if let Some(inner) = item
                        .strip_prefix("zz_clone(")
                        .and_then(|s| s.strip_suffix(')'))
                    {
                        // Escape-analysis borrow: when the callee param is
                        // proven read-only, strip the defensive clone and
                        // pass the live expression directly. `zz_clone(x)`
                        // only bumps the refcount; for readonly params the
                        // callee never retains, so the bump is unnecessary.
                        // Safe for any inner expression — the clone adds
                        // refcount traffic only, no evaluation-order change.
                        if !inner.is_empty() {
                            *item = inner.to_string();
                        }
                    }
                }
            }
            // ── Len native inlining: raw C field access ──────────────────
            // Bypass zz_call_native1(zz_vec_len, ...) box/unbox round-trip for
            // `vec.len(arr)` / `std.vec.len(arr)` / `std.len(arr)` / `len(arr)`
            // where the argument type is known at compile time. `len()` on a
            // local string inlines to `zz_str_char_len(s)` — a direct field
            // read with no box/unbox round-trip and no `zz_clone` temporary.
            if matches!(
                effective_name,
                "zz_len" | "zz_vec_len" | "std.vec.len" | "std.len"
            ) && args.len() == 1
            {
                if let Some(c_expr) = self.try_emit_len_raw(&args[0], names) {
                    return c_expr;
                }
            }
            // Math native inlining: raw libm calls on unboxed doubles,
            // bypassing the zz_value box/unbox round-trip through zz_call_nativeN.
            // try_emit_math_native_raw returns raw C expressions (e.g.
            // "(double)(sin(v))" or "(int64_t)(floor(v))"), so wrap them in
            // zz_float()/zz_int() to produce valid zz_value expressions.
            if let Some(c_expr) = Self::try_emit_math_native_raw(effective_name, args, names) {
                let wrapped = match effective_name {
                    "zz_math_floor" | "zz_math_ceil" => format!("zz_int({c_expr})"),
                    _ => format!("zz_float({c_expr})"),
                };
                return wrapped;
            }
            // Boxed-argument variant: unbox zz_value args based on ZZ type,
            // call libm directly, rebox as zz_float.
            if let Some(c_expr) = self.try_emit_math_native_raw_boxed(effective_name, args, names) {
                return c_expr;
            }
            // Monomorphized generic call: generic function called with
            // concrete scalar args → emit call to monomorphized version.
            // The monomorphized body is emitted after all regular functions
            // in lower(). Only fires when the ZZ body is available in this
            // compilation unit (stdlib generics keep the boxed path).
            if method_receiver.is_none() && named.is_empty() && !self.green_active() {
                if let Some(sig) = self.tp.funcs.get(&cname_for_native) {
                    // Skip stdlib functions — their scalar variants (_u / _T_)
                    // are not available in user programs and would be
                    // undefined symbols. Fall through to the boxed native-call
                    // path which resolves from libzz_stdlib.a.
                    let is_stdlib = is_stdlib_cname(&cname_for_native);
                    if !is_stdlib
                        && !sig.generics.is_empty()
                        && ordered_args.len() == sig.params.len()
                        && self.find_body(&cname_for_native).is_some()
                    {
                        let mut concrete_tys: Vec<zz_checker::Type> =
                            Vec::with_capacity(args.len());
                        let mut all_scalar = true;
                        for (i, arg) in args.iter().enumerate() {
                            let param_ty = sig.params.get(i).map(|(_, t)| t);
                            let zz_ty = match arg {
                                Expr::Ident { name, .. } => names.checker_types.get(name).cloned(),
                                Expr::Path { parts, .. } => {
                                    names.checker_types.get(&parts.join(".")).cloned()
                                }
                                Expr::Int { .. } if is_floatish_param(param_ty, &sig.ret) => {
                                    Some(zz_checker::Type::Float)
                                }
                                Expr::Int { .. } => Some(zz_checker::Type::Int),
                                Expr::Float { .. } => Some(zz_checker::Type::Float),
                                Expr::Bool { .. } => Some(zz_checker::Type::Bool),
                                _ => None,
                            };
                            match zz_ty {
                                Some(
                                    zz_checker::Type::Int
                                    | zz_checker::Type::Float
                                    | zz_checker::Type::Bool,
                                ) => concrete_tys.push(zz_ty.unwrap()),
                                _ => {
                                    all_scalar = false;
                                    break;
                                }
                            }
                        }
                        if all_scalar {
                            let mono_name = format!(
                                "zz_fn_{}_T_{}",
                                mangle(&cname_for_native),
                                concrete_tys
                                    .iter()
                                    .map(|t| match t {
                                        zz_checker::Type::Int => "int",
                                        zz_checker::Type::Float => "float",
                                        zz_checker::Type::Bool => "bool",
                                        _ => "unknown",
                                    })
                                    .collect::<Vec<_>>()
                                    .join("_")
                            );
                            self.monomorphizations_needed
                                .borrow_mut()
                                .insert((cname_for_native.clone(), concrete_tys));
                            // Emit call to monomorphized version.
                            let ret_c = Self::scalar_ctype(&sig.ret).unwrap_or("zz_value");
                            let mcf = mono_name;
                            let mut raws: Vec<String> = Vec::with_capacity(args.len());
                            for (i, arg) in args.iter().enumerate() {
                                let param_ty = sig.params.get(i).map(|(_, t)| t);
                                if let Some(raw) = scalar_operand_c(arg, names) {
                                    let raw = if is_floatish_param(param_ty, &sig.ret) {
                                        matches!(arg, Expr::Int { .. })
                                            .then(|| format!("(double){raw}"))
                                            .unwrap_or(raw)
                                    } else {
                                        raw
                                    };
                                    raws.push(raw);
                                } else {
                                    break;
                                }
                            }
                            // Only emit the monomorphized raw call when every
                            // arg lowered to a raw scalar; otherwise fall
                            // through to the boxed native-call path below.
                            if raws.len() == args.len() {
                                // Box the raw scalar result as a zz_value so
                                // the caller (emit_call's general convention)
                                // sees a boxed value, not a raw C scalar.
                                let call = if raws.is_empty() {
                                    format!("({mcf}())")
                                } else {
                                    format!("({mcf}({}))", raws.join(", "))
                                };
                                let boxed = match ret_c {
                                    "int64_t" => format!("zz_int{call}"),
                                    "double" => format!("zz_float{call}"),
                                    "bool" => format!("zz_bool{call}"),
                                    _ => call,
                                };
                                return boxed;
                            }
                        }
                    }
                }
            }
            // `int()`/`float()` return `Option<T>` (a boxed `zz_value`), so
            // neither cast is ever inlined to a raw C scalar — both take the
            // boxed native-call path (`zz_call_native1(zz_int_cast, ...)` /
            // `zz_call_native1(zz_float_cast, ...)`). `int(X) ?? default`
            // with scalar X is handled in the Elvis arm; `int()` as a
            // binary-op operand is folded separately in `scalar_operand_c`.
            // Inline the pure-reader string predicates: the per-call native
            // shim was the dominant cost in str-heavy loops, and these
            // helpers are tiny, error-free, allocation-free.
            let inl_str_fn = match effective_name {
                "zz_str_contains" if arg_items.len() == 2 => Some("zz_str_contains_inl"),
                "zz_str_startswith" if arg_items.len() == 2 => Some("zz_str_startswith_inl"),
                "zz_str_endswith" if arg_items.len() == 2 => Some("zz_str_endswith_inl"),
                "zz_str_byte_len" if arg_items.len() == 1 => Some("zz_str_byte_len_inl"),
                _ => None,
            };
            if let Some(f) = inl_str_fn {
                return format!("{f}({})", arg_items.join(", "));
            }
            return match arg_items.len() {
                1 => {
                    let a = &arg_items[0];
                    // Green yield (B3): a suspendable call in direct
                    // statement position inside a green closure suspends
                    // the task instead of parking the thread. The value
                    // travels through a frame temp cell so both the fresh
                    // path (stores the call result) and the resume path
                    // (loads the handed-off value at the label) converge
                    // on the same value string for the enclosing
                    // statement. Non-statement positions keep the
                    // blocking call (thread parks; always correct).
                    if stmt_direct
                        && self.green_active()
                        && (effective_name == "zz_chan_recv"
                            || effective_name == "zz_task_join_recv")
                    {
                        let green_fn = if effective_name == "zz_chan_recv" {
                            "zz_chan_recv_green"
                        } else {
                            "zz_task_join_recv_green"
                        };
                        let tmp = self.green_temp(names, out);
                        let k = self.green_resume_id();
                        let yv = names.fresh("_yv");
                        out.push_str(&format!(
                            "    {{ int _e = 0; zz_value {yv} = {green_fn}({a}, zz_fr, {k}, &_e);\n"
                        ));
                        out.push_str("      if (zz_green_suspended()) { return zz_unit(); }\n");
                        out.push_str(&format!("      {tmp} = {yv}; goto green_done_{k}; }}\n"));
                        out.push_str(&format!(
                            "    green_L_{k}: zz_green_resumed(); {tmp} = zz_fr->value; zz_fr->has_value = 0;\n"
                        ));
                        out.push_str(&format!("    green_done_{k}: ;\n"));
                        return tmp;
                    }
                    format!("zz_call_native1({effective_name}, {a})")
                }
                0 => format!("zz_call_native0({effective_name})"),
                2 => {
                    let a = &arg_items[0];
                    let b = &arg_items[1];
                    format!("zz_call_native2({effective_name}, {a}, {b})")
                }
                3 => {
                    let a = &arg_items[0];
                    let b = &arg_items[1];
                    let c = &arg_items[2];
                    format!("zz_call_native3({effective_name}, {a}, {b}, {c})")
                }
                4 => {
                    let a = &arg_items[0];
                    let b = &arg_items[1];
                    let c = &arg_items[2];
                    let d = &arg_items[3];
                    format!("zz_call_native4({effective_name}, {a}, {b}, {c}, {d})")
                }
                5 => {
                    let a = &arg_items[0];
                    let b = &arg_items[1];
                    let c = &arg_items[2];
                    let d = &arg_items[3];
                    let e = &arg_items[4];
                    format!("zz_call_native5({effective_name}, {a}, {b}, {c}, {d}, {e})")
                }
                6 => {
                    let a = &arg_items[0];
                    let b = &arg_items[1];
                    let c = &arg_items[2];
                    let d = &arg_items[3];
                    let e = &arg_items[4];
                    let f = &arg_items[5];
                    format!("zz_call_native6({effective_name}, {a}, {b}, {c}, {d}, {e}, {f})")
                }
                _ => "zz_unit()".to_string(),
            };
        }

        // Reachable native without a C runtime impl (VM-only surface,
        // e.g. Phase 3 HTTP): abort loudly with the missing name. The old
        // silent unit wedged programs — a retry loop matching on the
        // result never fires when the value is unit (http_tls_p3 spun
        // forever). The name is an internal dotted key (safe charset).
        //
        // A real ZZ body shadows the native classification: the
        // `std.`-twin rule above admits std-qualified ghosts (e.g.
        // `std.csv.len` reached via a conservative `.len` fallback)
        // of genuinely defined functions. Emitting the shim for those
        // would abort programs that work — fall through to the ZZ
        // call below instead (issue #222).
        let has_zz_body = self.reachable_funcs.contains(&cname_for_native)
            && (self.tp.funcs.contains_key(&cname_for_native)
                || self.is_impl_method(&cname_for_native));
        if is_native && !has_zz_body {
            // Record the offending native so the build can fail before
            // clang with a clear `BuildError::UnimplementedNative` (#715).
            self.unimplemented_natives
                .borrow_mut()
                .push(cname_for_native.clone());
            return format!("zz_unimplemented_native(\"{cname_for_native}\")");
        }

        // Bare-name fallback: the loader qualifies same-file calls, but a
        // bare `greet_user` can still arrive here (generated code, REPL).
        // A unique `*.name` reachable function is that same-file target.
        // A local binding (param, local, or closure capture) shadows any
        // module-level function of the same name (#437): skip the
        // fallback so the direct-call branch below cannot steal it —
        // the call falls through to the indirect closure-call branch,
        // which dispatches through the binding.
        let shadowed = names.lookup(&cname_for_native).is_some();
        let owned_fallback: Option<String>;
        let cname_ref: &str = if !shadowed
            && !cname_for_native.contains('.')
            && !self.reachable_funcs.contains(&cname_for_native)
            && !self.tp.funcs.contains_key(&cname_for_native)
        {
            let suffix = format!(".{cname_for_native}");
            let mut hits: Vec<&String> = self
                .reachable_funcs
                .iter()
                .filter(|f| f.ends_with(suffix.as_str()))
                .collect();
            hits.retain(|h| self.is_real_callee(h));
            hits.sort_unstable();
            hits.dedup();
            if hits.len() == 1 {
                owned_fallback = Some(hits[0].clone());
                owned_fallback
                    .as_deref()
                    .unwrap_or(cname_for_native.as_str())
            } else {
                owned_fallback = None;
                cname_for_native.as_str()
            }
        } else {
            owned_fallback = None;
            cname_for_native.as_str()
        };
        // Shadow `cname_for_native` with the resolved name for the rest of
        // this function (avoids touching every use below).
        let cname_for_native: String = cname_ref.to_string();
        let _ = &owned_fallback;

        // Canonical-to-short definition bridge: pure-ZZ bodies are
        // declared under short names (`path.join`) while selective-import
        // and canonical call spellings arrive as `std.path.join`. The
        // definition loop emits the short spelling, so reference it —
        // otherwise the call dangles (decl without def). Only remaps when
        // the canonical name has no definition of its own (user `std.*`
        // definitions, such as they are, keep exact match) — natives
        // never reach here without an impl (handled above).
        let cname_for_native: String = match cname_for_native.strip_prefix("std.") {
            Some(stripped) if self.tp.funcs.contains_key(stripped) => stripped.to_string(),
            _ => cname_for_native,
        };

        if !shadowed
            && (self.reachable_funcs.contains(&cname_for_native)
                || self.tp.funcs.contains_key(&cname_for_native))
            && (self.tp.funcs.contains_key(&cname_for_native)
                || self.find_func_def(&cname_for_native).is_some()
                || self.is_impl_method(&cname_for_native))
        {
            let cf = format!("zz_fn_{}", mangle(&cname_for_native));
            // Impl methods: callee signature is
            // `zz_fn_X(<struct>* self, zz_value* args, size_t argc)`.
            // The receiver is passed as a pointer; the remaining args
            // are boxed zz_values in the args array. Name-shape checked
            // (a free function taking a struct first is NOT a method).
            let is_impl_method = self.is_impl_method(&cname_for_native);
            if is_impl_method {
                if let Some(method_receiver) = method_receiver_for_call.as_ref() {
                    // Struct name from `ns.Type.method` (e.g. `main.Box`
                    // from `main.Box.inc`).
                    let sname: Option<String> = cname_for_native
                        .rsplit_once('.')
                        .map(|(s, _)| s.to_string());
                    // Builtin types (`str`, `int`, `float`, `bool`) use the
                    // regular function-call convention:
                    // `zz_fn_X(zz_value *args, size_t argc)` — receiver passed
                    // as first element of args array. User structs use the
                    // pointer-receiver convention:
                    // `zz_fn_X(<struct>* self, zz_value* args, size_t argc)`.
                    let is_builtin_type = sname
                        .as_deref()
                        .is_some_and(|s| matches!(s, "str" | "int" | "float" | "bool"));
                    let unboxed = sname.as_deref().is_some_and(|s| self.is_unboxed_struct(s));
                    // Unbox a boxed `zz_value` temp into a raw struct temp
                    // for unboxed-receiver methods. Boxed-receiver methods
                    // take `zz_value *self`, so the boxed temp passes
                    // directly.
                    let unbox_tmp = |boxed: &str, names: &mut NameCtx, out: &mut String| {
                        if unboxed {
                            let sname = sname.clone().unwrap_or_default();
                            let raw = names.fresh("_recv_raw");
                            let ctype = format!("zz_struct_{}", mangle(&sname));
                            out.push_str(&format!("    {ctype} {raw};\n"));
                            self.emit_unbox_struct(&sname, boxed, &raw, names, out);
                            raw
                        } else {
                            boxed.to_string()
                        }
                    };
                    let recv_val = if let Expr::Ident { name, .. } = method_receiver {
                        match names.lookup(name) {
                            Some(cid) => {
                                let cid = cid.to_string();
                                // Raw struct local: pass its address
                                // directly; mutations write back via
                                // `*self = v0` at every return. Boxed local
                                // (e.g. bound to a call/index result, or a
                                // boxed global): unbox into a temp, then
                                // copy the mutated `self` back to the home
                                // after the call so `c.inc()` persists.
                                let is_raw = names
                                    .lookup_type(name)
                                    .is_some_and(|t| t.starts_with("zz_struct_"));
                                if is_raw {
                                    cid
                                } else if is_builtin_type {
                                    // Builtin scalar types (`int`, `float`,
                                    // `bool`) are passed as boxed `zz_value`
                                    // in the args array, not as raw C
                                    // scalars. `names.lookup_type` returns
                                    // `int64_t`/`double`/`bool`, so
                                    // `auto_box` wraps with `zz_int` /
                                    // `zz_float` / `zz_bool`.
                                    auto_box(&cid, names.lookup_type(name))
                                } else {
                                    let raw = unbox_tmp(&cid, names, out);
                                    // Only unboxed (raw-struct) receivers need
                                    // write-back: non-unboxed boxed receivers
                                    // are mutated through the `zz_value *self`
                                    // pointer in place, so their boxed object
                                    // is updated directly.
                                    if unboxed {
                                        self.impl_self_writeback
                                            .replace(Some((cid.clone(), raw.clone())));
                                    }
                                    raw
                                }
                            }
                            None => self.emit_expr(method_receiver, names, out),
                        }
                    } else if let Expr::Path { parts, .. } = method_receiver {
                        // Promoted struct receiver (`u.Base`): emit the raw
                        // lvalue chain so `&(...)` takes the embedded
                        // object's address. Boxed receivers are not lvalues,
                        // so materialize them into a temp instead.
                        if let Some(lval) = self.emit_struct_lvalue(parts, names) {
                            lval
                        } else {
                            let rv = self.emit_expr(method_receiver, names, out);
                            let tmp = names.fresh("_recv");
                            out.push_str(&format!("    zz_value {tmp} = {rv};\n"));
                            unbox_tmp(&tmp, names, out)
                        }
                    } else {
                        // Arbitrary receiver (`arr[0]`, `make_pt()`, ...).
                        // Struct literals of unboxed structs lower to raw C
                        // structs, which cannot be assigned to `zz_value` —
                        // box them first. Everything else is already a boxed
                        // `zz_value` at runtime.
                        let recv_val = if let Expr::StructInit { name: sname, .. } = method_receiver
                        {
                            if self.is_unboxed_struct(sname) {
                                self.emit_boxed_value(sname, method_receiver, names, out)
                            } else {
                                let rv = self.emit_expr(method_receiver, names, out);
                                let boxed = names.fresh("_recv_box");
                                out.push_str(&format!("    zz_value {boxed} = {rv};\n"));
                                boxed
                            }
                        } else {
                            let rv = self.emit_expr(method_receiver, names, out);
                            let boxed = names.fresh("_recv_box");
                            out.push_str(&format!("    zz_value {boxed} = {rv};\n"));
                            boxed
                        };
                        unbox_tmp(&recv_val, names, out)
                    };
                    let rest_args: Vec<String> = arg_items.into_iter().skip(1).collect();
                    let rest_n = rest_args.len();
                    let call = if is_builtin_type {
                        // Builtin types: `zz_fn_X(zz_value *args, size_t argc)`
                        // — receiver passed as first element of args array.
                        let all_args: Vec<String> =
                            std::iter::once(recv_val.clone()).chain(rest_args).collect();
                        let n = all_args.len();
                        format!(
                            "{cf}((zz_value[]){{ {joined} }}, {n})",
                            joined = all_args.join(", "),
                            n = n
                        )
                    } else if rest_n == 0 {
                        format!("{cf}(&{recv_val}, NULL, 0)")
                    } else {
                        format!(
                            "{cf}(&{recv_val}, (zz_value[]){{ {joined} }}, {n})",
                            joined = rest_args.join(", "),
                            n = rest_n
                        )
                    };
                    // Emit the impl call into a temp, then copy the mutated
                    // `self` back to a boxed receiver home (`c.inc()` must
                    // persist). Statements stay ordered: unbox → call →
                    // write-back → result temp.
                    let result_tmp = names.fresh("_call");
                    out.push_str(&format!("    zz_value {result_tmp} = {call};\n"));
                    if let Some((home, raw)) = self.impl_self_writeback.borrow_mut().take() {
                        let boxed =
                            self.box_raw_struct(sname.as_deref().unwrap_or(""), &raw, names, out);
                        out.push_str(&format!("    zz_assign(&{home}, {boxed});\n"));
                    }
                    return result_tmp;
                }
                // No receiver (shouldn't happen for impl methods but
                // fall through to the regular path defensively).
            }
            // Unboxed fast path: scalar-specialized callee, receiver-free,
            // scalar args raw-provable (refcounted params pass as zz_value).
            // Emits `(ctype)cf_u(raw, ...)` with a cast marker so downstream
            // classifiers treat the result as a raw scalar. Anything else
            // keeps the boxed convention below.
            // Skip stdlib functions — their scalar variants (_u) are not
            // available in user programs and would be undefined symbols.
            let is_stdlib = is_stdlib_cname(&cname_for_native);
            if !is_stdlib && method_receiver.is_none() && named.is_empty() {
                if let Some(ret_c) = self.specialized_ret(&cname_for_native) {
                    let arity = self
                        .tp
                        .funcs
                        .get(&cname_for_native)
                        .map(|sig| sig.params.len())
                        .unwrap_or(usize::MAX);
                    if ordered_args.len() == arity {
                        // Per-param scalar mask: true = param is scalar (raw),
                        // false = param is refcounted (pass as zz_value).
                        let mask = names
                            .scalar_fn_sigs
                            .get(&cname_for_native)
                            .map(|(_, _, _, m)| m.as_slice())
                            .unwrap_or(&[]);
                        let mut raws: Vec<String> = Vec::with_capacity(ordered_args.len());
                        let mut all_ok = true;
                        for (i, (a, emitted)) in
                            ordered_args.iter().zip(arg_items.iter()).enumerate()
                        {
                            let is_scalar_param = mask.get(i).copied().unwrap_or(false);
                            if is_scalar_param {
                                // Scalar param: arg must be raw-provable.
                                match crate::context::raw_scalar_text(a, emitted, names) {
                                    Some((raw, _)) => raws.push(raw),
                                    None => {
                                        all_ok = false;
                                        break;
                                    }
                                }
                            } else {
                                // Refcounted param: pass the boxed zz_value through.
                                raws.push(emitted.clone());
                            }
                        }
                        if all_ok {
                            let args_s = raws.join(", ");
                            let call = if raws.is_empty() {
                                format!("{cf}_u()")
                            } else {
                                format!("{cf}_u({args_s})")
                            };
                            // Inside a _u body, args are raw scalars and the
                            // result must also be a raw C scalar (not boxed
                            // zz_value). Outside _u bodies, box the result.
                            if names.in_monomorphized_body {
                                return call;
                            }
                            // Box the raw scalar result as a zz_value so the
                            // caller (emit_call's general convention) sees a
                            // boxed value, not a raw C scalar.
                            let boxed = match ret_c {
                                "int64_t" => format!("zz_int({call})"),
                                "double" => format!("zz_float({call})"),
                                "bool" => format!("zz_bool({call})"),
                                _ => call,
                            };
                            return boxed;
                        }
                    }
                }
            }
            // ── Monomorphized generic call ──────────────────────────────
            // Generic function called with concrete scalar args: emit a call
            // to the monomorphized _mono variant with raw args. The
            // monomorphized function body is emitted after all regular
            // functions in lower().
            if method_receiver.is_none() && named.is_empty() && !self.green_active() {
                if let Some(sig) = self.tp.funcs.get(&cname_for_native) {
                    // Skip stdlib functions — their scalar variants (_u / _T_)
                    // are not available in user programs and would be
                    // undefined symbols. Fall through to the boxed native-call
                    // path which resolves from libzz_stdlib.a.
                    let is_stdlib = is_stdlib_cname(&cname_for_native);
                    if !is_stdlib
                        && !sig.generics.is_empty()
                        && ordered_args.len() == sig.params.len()
                        && self.find_body(&cname_for_native).is_some()
                    {
                        let mut concrete_tys: Vec<zz_checker::Type> =
                            Vec::with_capacity(ordered_args.len());
                        let mut all_scalar = true;
                        for (i, arg) in ordered_args.iter().enumerate() {
                            let param_ty = sig.params.get(i).map(|(_, t)| t);
                            let zz_ty = match arg {
                                Expr::Ident { name, .. } => names.checker_types.get(name).cloned(),
                                Expr::Path { parts, .. } => {
                                    names.checker_types.get(&parts.join(".")).cloned()
                                }
                                Expr::Int { .. } if is_floatish_param(param_ty, &sig.ret) => {
                                    Some(zz_checker::Type::Float)
                                }
                                Expr::Int { .. } => Some(zz_checker::Type::Int),
                                Expr::Float { .. } => Some(zz_checker::Type::Float),
                                Expr::Bool { .. } => Some(zz_checker::Type::Bool),
                                _ => self.ty_at(names, arg.span()).cloned(),
                            };
                            match zz_ty {
                                Some(
                                    zz_checker::Type::Int
                                    | zz_checker::Type::Float
                                    | zz_checker::Type::Bool,
                                ) => {
                                    concrete_tys.push(zz_ty.unwrap());
                                }
                                _ => {
                                    all_scalar = false;
                                    break;
                                }
                            }
                        }
                        if all_scalar {
                            let mono_name = format!(
                                "{}_T_{}",
                                cf,
                                concrete_tys
                                    .iter()
                                    .map(|t| match t {
                                        zz_checker::Type::Int => "int".to_string(),
                                        zz_checker::Type::Float => "float".to_string(),
                                        zz_checker::Type::Bool => "bool".to_string(),
                                        _ => "unknown".to_string(),
                                    })
                                    .collect::<Vec<_>>()
                                    .join("_")
                            );
                            // Record for emission after all regular functions.
                            // Substitute the return type: if it names a generic
                            // parameter, use the concrete type from concrete_tys.
                            let ret_ty = if let zz_checker::Type::Named(ret_name) = &sig.ret {
                                sig.generics
                                    .iter()
                                    .position(|g| g == ret_name)
                                    .map(|i| concrete_tys[i].clone())
                                    .unwrap_or_else(|| sig.ret.clone())
                            } else {
                                sig.ret.clone()
                            };
                            let ret_c = Self::scalar_ctype(&ret_ty).unwrap_or("zz_value");
                            // Emit call to monomorphized version. Every
                            // argument must be a raw C scalar — the
                            // monomorphized signature takes raw scalars, so
                            // a boxed argument must fall through to the
                            // generic boxed entry point below.
                            let mut raws: Vec<String> = Vec::with_capacity(ordered_args.len());
                            let mut all_raw = true;
                            for (i, (arg, emitted)) in
                                ordered_args.iter().zip(arg_items.iter()).enumerate()
                            {
                                let param_ty = sig.params.get(i).map(|(_, t)| t);
                                let raw = match crate::context::raw_scalar_text(arg, emitted, names)
                                {
                                    Some((raw, _)) => raw,
                                    None => {
                                        all_raw = false;
                                        break;
                                    }
                                };
                                let raw = if is_floatish_param(param_ty, &sig.ret) {
                                    matches!(arg, Expr::Int { .. })
                                        .then(|| format!("(double){raw}"))
                                        .unwrap_or(raw)
                                } else {
                                    raw
                                };
                                raws.push(raw);
                            }
                            if all_raw && ret_c != "zz_value" {
                                let cname_for_key = cname_for_native.clone();
                                self.monomorphizations_needed
                                    .borrow_mut()
                                    .insert((cname_for_key.clone(), concrete_tys));
                                names.scalar_fn_sigs.insert(
                                    cname_for_key,
                                    (
                                        ret_c,
                                        ordered_args.len(),
                                        true,
                                        vec![true; ordered_args.len()],
                                    ),
                                );
                                let mcf = mono_name;
                                let call = if raws.is_empty() {
                                    format!("{mcf}()")
                                } else {
                                    format!("{mcf}({})", raws.join(", "))
                                };
                                // Inside a _u body, args are raw scalars and the
                                // result must also be a raw C scalar (not boxed
                                // zz_value). Outside _u bodies, box the result.
                                if names.in_monomorphized_body {
                                    return call;
                                }
                                // Box the raw scalar result as a zz_value so the
                                // caller (emit_call's general convention) sees a
                                // boxed value, not a raw C scalar.
                                let boxed = match ret_c {
                                    "int64_t" => format!("zz_int({call})"),
                                    "double" => format!("zz_float({call})"),
                                    "bool" => format!("zz_bool({call})"),
                                    _ => call,
                                };
                                return boxed;
                            }
                        }
                    }
                }
            }
            if arg_items.is_empty() {
                return format!("{cf}(NULL, 0)");
            }
            // Escape-analysis borrow (#383): arguments to proven read-only
            // parameters pass the live expression instead of a retained
            // share. `zz_clone(x)` only bumps the refcount; for readonly
            // params the callee never retains, so the bump is unnecessary.
            // Same shape guard as the read-only-native fast path above:
            // skipped under green (suspend/resume) and for method calls,
            // and requires 1:1 arg alignment as a structural backstop.
            // Non-DB params have no cleanup attribute (caller-managed), so
            // borrowing is safe — the callee never releases them.
            if !self.green_active()
                && method_receiver.is_none()
                && named.is_empty()
                && arg_items.len() == ordered_args.len()
            {
                for (i, item) in arg_items.iter_mut().enumerate() {
                    if !Self::param_is_readonly(&self.readonly_params, &cname, i) {
                        continue;
                    }
                    if let Some(inner) = item
                        .strip_prefix("zz_clone(")
                        .and_then(|s| s.strip_suffix(')'))
                    {
                        // Escape-analysis borrow: when the callee param is
                        // proven read-only, strip the defensive clone and
                        // pass the live expression directly. `zz_clone(x)`
                        // only bumps the refcount; for readonly params the
                        // callee never retains, so the bump is unnecessary.
                        // Safe for any inner expression — the clone adds
                        // refcount traffic only, no evaluation-order change.
                        if !inner.is_empty() {
                            *item = inner.to_string();
                        }
                    }
                }
            }
            return format!(
                "({cf}((zz_value[]){{ {joined} }}, {n}))",
                joined = arg_items.join(", "),
                n = arg_items.len()
            );
        }

        // Indirect closure call: `f(args)` where `f` is a local/global
        // holding a closure value, not a statically-known func. Previously
        // this fell through to `zz_unit()`, so any first-class closure
        // invocation (`f := make_adder(); f(5)`) silently returned unit.
        // Dispatch through the null-safe `zz_call_closure` helper: genuine
        // closures get called, non-closure values keep the old unit result.
        if method_receiver.is_none() {
            // Resolve first (immutable borrow ends), then emit (mutable borrow).
            enum Indirect {
                Known,
                Other,
                No,
            }
            let kind = match callee {
                Expr::Ident { name, .. } => {
                    if names.lookup(name).is_some() {
                        Indirect::Known
                    } else {
                        Indirect::No
                    }
                }
                Expr::Path { parts, .. } => {
                    let joined = parts.join(".");
                    if self.is_func_field_call(parts, names) {
                        // Func-typed struct field value (`e.run`): evaluate
                        // the field read, then `zz_call_closure`.
                        Indirect::Other
                    } else if names.lookup(&joined).is_some() {
                        Indirect::Known
                    } else if parts
                        .last()
                        .is_some_and(|last| names.lookup(last).is_some())
                    {
                        // Qualified closure var (`function_types.transform`):
                        // globals are seeded bare, so accept the leaf.
                        Indirect::Known
                    } else {
                        Indirect::No
                    }
                }
                // Arbitrary callee expression (e.g. `make_adder()(5)`):
                // evaluate it, then dispatch. `Field` callees are method-ish
                // and keep the old unit fallback — except func-typed struct
                // fields, which evaluate to a function value like any
                // other indirect callee.
                _ if !matches!(callee, Expr::Field { .. })
                    || self.is_func_field_callee(callee, names) =>
                {
                    Indirect::Other
                }
                _ => Indirect::No,
            };
            let closure_val: Option<String> = match kind {
                Indirect::No => None,
                Indirect::Other => Some(self.emit_expr(callee, names, out)),
                Indirect::Known => {
                    // Qualified closure var lowers via its bare global
                    // (`function_types.transform` → `transform` global);
                    // `emit_expr` on the qualified path would yield unit.
                    if let Expr::Path { parts, .. } = callee {
                        let joined = parts.join(".");
                        let leaf_hit = names.lookup(&joined).is_none()
                            && parts
                                .last()
                                .is_some_and(|last| names.lookup(last).is_some());
                        if leaf_hit {
                            let leaf = Expr::Ident {
                                name: parts.last().cloned().unwrap_or_default(),
                                span: callee.span(),
                                node_id: zz_frontend::ast::NodeId::default(),
                            };
                            Some(self.emit_expr(&leaf, names, out))
                        } else {
                            Some(self.emit_expr(callee, names, out))
                        }
                    } else {
                        Some(self.emit_expr(callee, names, out))
                    }
                }
            };
            if let Some(cv) = closure_val {
                if arg_items.is_empty() {
                    return format!("zz_call_closure({cv}, NULL, 0)");
                }
                return format!(
                    "zz_call_closure({cv}, (zz_value[]){{ {joined} }}, {n})",
                    joined = arg_items.join(", "),
                    n = arg_items.len()
                );
            }
        }

        "zz_unit()".to_string()
    }

    // ── Cross-function inlining (Phase 3) ─────────────────────────────

    /// Try to inline a call to a small, pure user function at the call site.
    ///
    /// Returns `Some(c_expr)` if the call was inlined into a pure C
    /// expression, `None` to fall through to `emit_call`.
    fn try_inline_user_func(
        &self,
        callee: &Expr,
        args: &[Expr],
        named: &[(Ident, Expr)],
        names: &mut NameCtx,
        out: &mut String,
    ) -> Option<String> {
        // Resolve the callee to a dotted function name (`add` for same-module,
        // `lib.add` for cross-module). Only direct callees inline:
        //   - Expr::Ident  → same-module user function
        //   - Expr::Path [2 parts] → cross-module user function (`mod.func`)
        // Path/method/longer-path callees are natives or indirect dispatch.
        let name: String = match callee {
            Expr::Ident { name, .. } => name.as_str().to_string(),
            Expr::Path { parts, .. } if parts.len() == 2 => {
                let joined = parts.join(".");
                // The module alias must not be bound to a local value (that
                // would make `mod.func` a field access on a local object).
                if names.lookup(&parts[0]).is_some() {
                    return None;
                }
                joined
            }
            _ => return None,
        };
        // No named args: substitution gets complicated.
        if !named.is_empty() {
            return None;
        }
        // Callee must not be shadowed by a local binding.
        if names.lookup(name.as_str()).is_some() {
            return None;
        }
        // Must be a known user function.
        if !self.reachable_funcs.contains(name.as_str())
            && !self.tp.funcs.contains_key(name.as_str())
        {
            return None;
        }
        // Not an impl method (receiver handling too complex for simple inline).
        if self.is_impl_method(&name) {
            return None;
        }
        // Find the function body (find_body matches dotted names).
        let (params, body) = self.find_body(&name)?;
        // ≤ MAX_INLINE_PARAMS params, arity must match.
        if params.len() > super::context::MAX_INLINE_PARAMS || params.len() != args.len() {
            return None;
        }
        let stmts = &body.stmts;
        let Some(Stmt::Return {
            value: Some(ret_expr),
            ..
        }) = stmts.last()
        else {
            return None;
        };
        // Return expr must be side-effect-free.
        if !self.is_pure_expr(ret_expr, names) {
            return None;
        }
        // Not recursive (mentions the full dotted callee name).
        if mentions_ident(ret_expr, &name) {
            return None;
        }
        // Single-statement body: emit plain expression as before.
        if stmts.len() == 1 {
            let mut subst: std::collections::HashMap<String, Expr> =
                std::collections::HashMap::new();
            for (p, a) in params.iter().zip(args.iter()) {
                subst.insert(p.name.name.clone(), a.clone());
            }
            let substituted = self.substitute_expr(ret_expr, &subst);
            let emitted = self.emit_expr(&substituted, names, out);
            // Scalar-returning functions produce raw C scalars (int64_t/
            // double/bool), not boxed zz_value. zz_clone expects a zz_value,
            // so wrapping a raw scalar is a C type error. Only wrap
            // non-scalar return types.
            let returns_scalar = matches!(
                self.tp.funcs.get(name.as_str()).map(|f| &f.ret),
                Some(zz_checker::Type::Int)
                    | Some(zz_checker::Type::Float)
                    | Some(zz_checker::Type::Bool)
            );
            return Some(if returns_scalar {
                emitted
            } else {
                format!("zz_clone({emitted})")
            });
        }
        // Multi-statement body: all preceding statements must be pure
        // (no calls with side effects, no match, no closures). Decl/assign
        // of pure exprs are fine.
        for stmt in &stmts[..stmts.len() - 1] {
            if !self.is_pure_stmt(stmt, names) {
                return None;
            }
        }
        // Substitute params with args in every statement + return expr.
        let mut subst: std::collections::HashMap<String, Expr> = std::collections::HashMap::new();
        for (p, a) in params.iter().zip(args.iter()) {
            subst.insert(p.name.name.clone(), a.clone());
        }
        let substituted_ret = self.substitute_expr(ret_expr, &subst);
        // Emit preceding statements inline, then the return value as the final
        // expression-statement of the GNU compound statement expression
        // `({ ...; ret_expr; })` (the trailing `;` is required by C).
        // Push a scope so locals declared by preceding statements (e.g.
        // `half := n / 2` in `is_even`) don't leak into subsequent inline
        // call sites, where `is_redecl` would reuse the old C id across
        // separate `{}` blocks where it isn't in scope.
        names.push_scope();
        let mut body_out: String = String::new();
        for stmt in &stmts[..stmts.len() - 1] {
            let substituted = self.substitute_stmt(stmt, &subst);
            self.emit_stmt(&substituted, names, &mut body_out, false);
        }
        let ret_val = {
            let emitted = self.emit_expr(&substituted_ret, names, &mut body_out);
            // Scalar-returning functions produce raw C scalars, not boxed
            // zz_value — zz_clone expects a zz_value, so skip it for scalars.
            let returns_scalar = matches!(
                self.tp.funcs.get(name.as_str()).map(|f| &f.ret),
                Some(zz_checker::Type::Int)
                    | Some(zz_checker::Type::Float)
                    | Some(zz_checker::Type::Bool)
            );
            if returns_scalar {
                emitted
            } else {
                format!("zz_clone({emitted})")
            }
        };
        names.pop_scope();
        body_out.push_str(&format!("    {ret_val};\n"));
        Some(format!("({{\n{body_out}}})"))
    }

    /// Check if a statement is side-effect-free (safe to inline).
    ///
    /// Conservative: decl/assign of pure expressions are pure; anything
    /// that calls a function, mutates state, or contains a match/closure
    /// is not.
    fn is_pure_stmt(&self, stmt: &Stmt, names: &NameCtx) -> bool {
        // Only Decl of a pure expression and pure Expr are safe to inline;
        // everything else (control flow, assignments, imports, decls with
        // impure initializers, etc.) conservatively rejects inlining.
        match stmt {
            Stmt::Decl { value, .. } => self.is_pure_expr(value, names),
            Stmt::Expr(e) => self.is_pure_expr(e, names),
            _ => false,
        }
    }

    /// Substitute parameters with call arguments throughout a statement.
    fn substitute_stmt(
        &self,
        stmt: &Stmt,
        subst: &std::collections::HashMap<String, Expr>,
    ) -> Stmt {
        match stmt {
            Stmt::Decl {
                ty,
                name,
                value,
                span,
                pub_,
                is_const,
                is_state,
                node_id,
            } => Stmt::Decl {
                ty: ty.clone(),
                name: name.clone(),
                value: self.substitute_expr(value, subst),
                span: *span,
                pub_: *pub_,
                is_const: *is_const,
                is_state: *is_state,
                node_id: *node_id,
            },
            Stmt::Expr(e) => Stmt::Expr(self.substitute_expr(e, subst)),
            other => other.clone(),
        }
    }

    /// Check if an expression is side-effect-free (safe to inline).
    ///
    /// Conservative: returns `false` for anything that might have side
    /// effects (calls to non-specialized functions, closures, match, etc.).
    fn is_pure_expr(&self, e: &Expr, names: &NameCtx) -> bool {
        match e {
            Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::Str { .. } => true,
            Expr::Ident { .. } => true,
            Expr::Paren { expr, .. } => self.is_pure_expr(expr, names),
            Expr::Binary { left, right, .. } => {
                self.is_pure_expr(left, names) && self.is_pure_expr(right, names)
            }
            Expr::Call { callee, args, .. } => {
                // Calls to scalar-specialized functions are pure.
                if let Expr::Ident { name, .. } = callee.as_ref() {
                    if names.scalar_fn_sigs.contains_key(name.as_str()) {
                        return args.iter().all(|a| self.is_pure_expr(a, names));
                    }
                }
                false
            }
            Expr::Field { obj, .. } => self.is_pure_expr(obj, names),
            Expr::Path { parts, .. } => {
                // Path to a const/global is pure; path to a call is not.
                // Conservative: only allow short ident chains that aren't
                // bound locals (they're consts/globals).
                parts.len() <= 2 && names.lookup(&parts.join(".")).is_none()
            }
            _ => false,
        }
    }

    /// Substitute parameter names with argument expressions in an expression tree.
    ///
    /// Replaces `Expr::Ident { name: param_name }` nodes with the
    /// corresponding argument `Expr`. Non-matching idents are left
    /// unchanged (they'll be resolved by `emit_expr` against `names`).
    fn substitute_expr(&self, e: &Expr, subst: &std::collections::HashMap<String, Expr>) -> Expr {
        match e {
            Expr::Ident { name, .. } => {
                if let Some(replacement) = subst.get(name) {
                    (*replacement).clone()
                } else {
                    e.clone()
                }
            }
            Expr::Binary {
                op,
                left,
                right,
                span,
                node_id,
            } => Expr::Binary {
                op: *op,
                left: Box::new(self.substitute_expr(left, subst)),
                right: Box::new(self.substitute_expr(right, subst)),
                span: *span,
                node_id: *node_id,
            },
            Expr::Paren {
                expr,
                span,
                node_id,
            } => Expr::Paren {
                expr: Box::new(self.substitute_expr(expr, subst)),
                span: *span,
                node_id: *node_id,
            },
            Expr::Field {
                obj,
                name,
                span,
                node_id,
            } => Expr::Field {
                obj: Box::new(self.substitute_expr(obj, subst)),
                name: name.clone(),
                span: *span,
                node_id: *node_id,
            },
            Expr::Path {
                parts,
                span,
                node_id,
            } => Expr::Path {
                parts: parts.clone(),
                span: *span,
                node_id: *node_id,
            },
            Expr::Call {
                callee,
                args,
                named,
                span,
                node_id,
            } => Expr::Call {
                callee: Box::new(self.substitute_expr(callee, subst)),
                args: args
                    .iter()
                    .map(|a| self.substitute_expr(a, subst))
                    .collect(),
                named: named
                    .iter()
                    .map(|(i, v)| (i.clone(), self.substitute_expr(v, subst)))
                    .collect(),
                span: *span,
                node_id: *node_id,
            },
            Expr::Unary {
                op,
                expr,
                span,
                node_id,
            } => Expr::Unary {
                op: *op,
                expr: Box::new(self.substitute_expr(expr, subst)),
                span: *span,
                node_id: *node_id,
            },
            other => other.clone(),
        }
    }

    /// Emit an expression in tail/return position as a `zz_value`.
    ///
    /// Every generated function returns `zz_value`, but unboxed structs
    /// lower to raw C structs. A tail that is (or names) an unboxed
    /// struct must be boxed into a runtime object first — otherwise C
    /// rejects `return <raw struct>` / `tmp = <raw struct>`. Scalars
    /// keep the existing `box_scalar_operand` path; anything already
    /// boxed passes through unchanged.
    pub(crate) fn emit_tail_value(
        &self,
        e: &Expr,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        // Check BEFORE emitting so side-effecting values emit exactly once.
        if let Expr::StructInit { name, .. } = e {
            if self.is_unboxed_struct(name) {
                return self.emit_boxed_value(name, e, names, out);
            }
        }
        if let Some(sname) = self.unboxed_struct_of_expr(e, names) {
            return self.emit_boxed_value(&sname, e, names, out);
        }
        let v = self.emit_expr(e, names, out);
        box_scalar_operand(e, names, &v)
    }

    /// Lower a user-enum construction (`Token.IntLit(1)`).
    ///
    /// Fixed mode (`enum Token { ... }`): a boxed runtime `ObjectValue`,
    /// identical to the VM/`Interp` representation — all engines agree.
    /// Variable mode (`enum Name.. { ... }`): a flat tagged-union C struct
    /// `{ tag, payload }` sized to the active variant, with no heap object
    /// and no padding to the largest variant. The flat expression is used
    /// directly in flat contexts (locals, params, returns, match); callers
    /// that need a `zz_value` box it via [`Self::box_enum_operand`].
    /// `enum_name` arrives canonicalized from the HIR type.
    pub(crate) fn emit_enum_construction(
        &self,
        enum_name: &str,
        variant: String,
        args: &[Expr],
        named: &[(Ident, Expr)],
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let qualified = format!("{enum_name}.{variant}");
        // Variable mode: flat tagged-union value `{ tag, payload }`.
        if self.is_variable_enum(enum_name) {
            return self.emit_enum_construction_flat(enum_name, &variant, args, names, out);
        }
        // Fixed mode: boxed object (unchanged representation).
        let obj_tmp = names.fresh("__enum");
        if args.is_empty() && named.is_empty() {
            out.push_str(&format!(
                "    zz_value {obj_tmp} = zz_object_new(\"{qualified}\", NULL, 0);\n",
            ));
            return obj_tmp;
        }
        // Multi-field tuple payloads: emit one field per positional arg,
        // named "value0", "value1", ... (single field keeps "value").
        let n = args.len();
        let names_arr_tmp = names.fresh("__enum_fields");
        // Declare field names array
        out.push_str(&format!("    zz_value {names_arr_tmp}[{n}];\n"));
        for (i, _arg) in args.iter().enumerate() {
            let field_name = if n == 1 {
                "value".to_string()
            } else {
                format!("value{i}")
            };
            out.push_str(&format!(
                "    {names_arr_tmp}[{i}] = zz_str_static(\"{field_name}\");\n",
            ));
        }
        // Create the object first (mirrors boxed struct init ordering)
        out.push_str(&format!(
            "    zz_value {obj_tmp} = zz_object_new(\"{qualified}\", {names_arr_tmp}, {n});\n",
        ));
        // Then set each field from the evaluated arg expressions
        for (i, arg) in args.iter().enumerate() {
            self.fmt_borrow.set(true);
            let raw = self.emit_expr(arg, names, out);
            let boxed = box_scalar_operand(arg, names, &raw);
            let boxed = self.box_struct_operand(arg, boxed, &raw, names, out);
            let field_name = if n == 1 {
                "value".to_string()
            } else {
                format!("value{i}")
            };
            out.push_str(&format!(
                "    zz_object_set_field(&{obj_tmp}, \"{field_name}\", {boxed});\n",
            ));
        }
        obj_tmp
    }

    /// Lower a variable-mode enum construction to a flat tagged-union
    /// expression: `({ .tag = ZZ_ENUM_Enum_Variant, .payload = { .member_v = <arg> } })`.
    /// The result has type `zz_enum_<mangled>` and is used directly in flat
    /// contexts; `box_enum_operand` converts it to a `zz_value` when needed.
    fn emit_enum_construction_flat(
        &self,
        enum_name: &str,
        variant: &str,
        args: &[Expr],
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let sig = self
            .tp
            .enums
            .get(enum_name)
            .expect("variable enum registered");
        let tag_const = self.enum_tag_const(enum_name, variant);
        let member = format!("{}_v", variant);
        let payload = match sig
            .variants
            .iter()
            .find(|(v, _)| v == variant)
            .and_then(|(_, p)| p.as_ref())
        {
            None => "{}".to_string(),
            Some(ty) => {
                // Evaluate each positional arg once, in order, then build the
                // payload union member. Single payload → `.member_v = <arg>`;
                // tuple payload → anonymous struct `{ .f0 = <a0>, .f1 = <a1> }`.
                let payload_expr = if args.is_empty() {
                    String::new()
                } else {
                    match ty {
                        zz_checker::Type::Tuple(ts) => {
                            // Tuple payload → anonymous struct `{ .f0 = <a0>, .f1 = <a1> }`.
                            let mut inits = Vec::new();
                            for (i, (t, arg)) in ts.iter().zip(args.iter()).enumerate() {
                                let raw = self.emit_expr(arg, names, out);
                                let ident = if let Expr::Ident { name, .. } = arg {
                                    Some(name.as_str())
                                } else {
                                    None
                                };
                                let val = self.enum_payload_value(t, &raw, names, ident);
                                inits.push(format!(".f{} = {}", i, val));
                            }
                            format!("{{ {} }}", inits.join(", "))
                        }
                        _ => {
                            // Single payload → the value, extracting scalars
                            // from their boxed `zz_value` form (args arrive
                            // boxed from `emit_expr`).
                            let arg = &args[0];
                            let raw = self.emit_expr(arg, names, out);
                            let ident = if let Expr::Ident { name, .. } = arg {
                                Some(name.as_str())
                            } else {
                                None
                            };
                            self.enum_payload_value(ty, &raw, names, ident)
                        }
                    }
                };
                format!("{{ .{} = {} }}", member, payload_expr)
            }
        };
        let c_type = self.enum_c_type(enum_name);
        let flat_expr = format!(
            "({c_type}) {{ .tag = {}, .payload = {} }}",
            tag_const, payload
        );
        // Declaration statement when there are side-effecting args: the args
        // were already emitted inline above (each `emit_expr` pushes to `out`),
        // so the flat_expr is a pure composite of the emitted temps. No extra
        // statement needed.
        flat_expr
    }

    /// Build the C value for one payload field of type `ty`, given the
    /// already-emitted operand `raw`. Scalars pass through raw (they are the
    /// union member's C type); structs/enums use their flat/representative
    /// form; anything else is boxed into a `zz_value` (union members typed
    /// `zz_value` hold a boxed object).
    /// Build the C value for one payload field of type `ty`, given the
    /// already-emitted operand `raw` (an `emit_expr` result, so scalars arrive
    /// boxed as `zz_value`). Extracts `.i`/`.f`/`.b` for scalars unless `raw`
    /// is already a raw scalar; structs/enums pass through as-is.
    fn enum_payload_value(
        &self,
        ty: &zz_checker::Type,
        raw: &str,
        names: &NameCtx,
        ident: Option<&str>,
    ) -> String {
        let is_raw = crate::context::emitted_is_raw_scalar(raw, names, ident);
        match ty {
            zz_checker::Type::Int if !is_raw => format!("({raw}).i"),
            zz_checker::Type::Float if !is_raw => format!("({raw}).f"),
            zz_checker::Type::Bool if !is_raw => format!("({raw}).b"),
            _ => raw.to_string(),
        }
    }

    /// Like [`Self::struct_box_name`] for variable-mode enums: returns
    /// `(enum_name, variant)` when `e` is an enum construction expression
    /// whose type is a variable-mode enum, else `None`. Used to box a flat
    /// enum operand back into a `zz_value` at call/return/local boundaries.
    /// Like [`Self::resolve_enum_key`]: find the canonical enum table key by
    /// last-segment match on `head` (e.g. `"Shape"` matches `"vm_test.Shape"`).
    fn enum_key_by_last_segment(&self, head: &str) -> Option<String> {
        self.tp
            .enums
            .keys()
            .find(|k| k.split('.').next_back() == Some(head))
            .cloned()
    }

    pub(crate) fn enum_box_name(&self, e: &Expr, _names: &NameCtx) -> Option<(String, String)> {
        if let Expr::Call { callee, .. } = e {
            if let Expr::Path { parts, .. } = callee.as_ref() {
                if parts.len() >= 2 {
                    let head = parts[..parts.len() - 1].join(".");
                    let variant = parts.last().cloned().unwrap_or_default();
                    // Resolve by last-segment match so bare heads (`"Shape"`)
                    // match qualified table keys (`"vm_test.Shape"`).
                    if let Some(ename) = self.enum_key_by_last_segment(&head) {
                        if self
                            .resolve_enum(&ename)
                            .map(|s| s.variable)
                            .unwrap_or(false)
                            && self
                                .resolve_enum(&ename)
                                .map(|s| s.variants.iter().any(|(v, _)| *v == variant))
                                .unwrap_or(false)
                        {
                            return Some((ename, variant));
                        }
                    }
                }
            }
        }
        None
    }

    /// Returns the enum name when `e`'s type is a variable-mode enum, else
    /// `None`. Used to decide whether a call argument of flat enum type needs
    /// runtime tag-switch boxing at the `zz_value` boundary.
    pub(crate) fn enum_arg_type(&self, e: &Expr, names: &NameCtx) -> Option<String> {
        let enum_name = self.ty_at(names, e.span()).and_then(|t| match t {
            zz_checker::Type::Enum(name, _) => Some(name.clone()),
            _ => None,
        })?;
        self.is_variable_enum(enum_name.as_str())
            .then_some(enum_name)
    }

    /// Box an already-emitted flat variable-mode enum operand (`raw`, of
    /// type `zz_enum_<enum>`) into a runtime `zz_value` ObjectValue carrying
    /// the variant's tag and payload field — mirroring fixed-mode enum
    /// construction so all engines see the same `Object` shape.
    pub(crate) fn box_enum_operand(
        &self,
        enum_name: &str,
        variant: &str,
        raw: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let qualified = format!("{enum_name}.{variant}");
        let sig = self
            .resolve_enum(enum_name)
            .expect("variable enum registered");
        let payload_ty = sig
            .variants
            .iter()
            .find(|(v, _)| *v == variant)
            .and_then(|(_, p)| p.as_ref());
        // Field expressions are built from the flat operand's payload member:
        // `({raw}).payload.<member_v>` (single) or `.f{i}` (tuple element).
        let member = format!("{}_v", variant);
        let field_expr = format!("({raw}).payload.{member}");
        let payload_fields = payload_ty
            .map(|ty| self.box_payload_fields(ty, &field_expr, names, out))
            .unwrap_or_default();
        let n = payload_fields.len();
        let obj_tmp = names.fresh("__enumbox");
        let names_arr_tmp = names.fresh("__enumbox_fields");
        out.push_str(&format!("    zz_value {names_arr_tmp}[{n}];\n"));
        for (i, (fname, _)) in payload_fields.iter().enumerate() {
            out.push_str(&format!(
                "    {names_arr_tmp}[{i}] = zz_str_static(\"{fname}\");\n",
            ));
        }
        out.push_str(&format!(
            "    zz_value {obj_tmp} = zz_object_new(\"{qualified}\", {names_arr_tmp}, {n});\n",
        ));
        for (fname, ctor) in &payload_fields {
            out.push_str(&format!(
                "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {ctor});\n",
            ));
        }
        obj_tmp
    }

    /// Box an arbitrary flat variable-mode enum value (`raw`, type
    /// `zz_enum_<enum>`) into a runtime `zz_value` ObjectValue at a
    /// `zz_value` boundary (call argument, return, local stored as zz_value).
    /// The variant is determined at runtime from `raw.tag`, so this works for
    /// locals and values whose variant isn't statically known. `raw` is
    /// evaluated once into a temp to avoid duplicating side effects.
    pub(crate) fn box_enum_value(
        &self,
        raw: &str,
        enum_name: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let sig = self
            .resolve_enum(enum_name)
            .expect("variable enum registered");
        let val_tmp = names.fresh("_ebox_val");
        // Resolve to the canonical (possibly qualified) enum key so the
        // mangled type name matches the typedef emitted in
        // `lower_variable_enums_preamble`.
        let enum_key = self
            .resolve_enum_key(enum_name)
            .unwrap_or_else(|| enum_name.to_string());
        out.push_str(&format!(
            "    zz_enum_{} {val_tmp} = ({raw});\n",
            mangle(&enum_key)
        ));
        let obj_tmp = names.fresh("__enumboxval");
        out.push_str(&format!("    zz_value {obj_tmp} = zz_unit();\n"));
        out.push_str(&format!("    switch ({val_tmp}.tag) {{\n"));
        for (vname, payload) in sig.variants.iter() {
            let tag_const = self.enum_tag_const(enum_name, vname.as_str());
            let has_payload = payload.is_some();
            out.push_str(&format!("        case {}: {{\n", tag_const));
            let n = if has_payload { 1 } else { 0 };
            let fields_tmp = names.fresh("_ebox_fields");
            out.push_str(&format!("            zz_value {fields_tmp}[{n}];\n"));
            for k in 0..n {
                out.push_str(&format!(
                    "            {fields_tmp}[{k}] = zz_str_static(\"value\");\n",
                ));
            }
            out.push_str(&format!(
                "            {obj_tmp} = zz_object_new(\"{enum_name}.{vname}\", {fields_tmp}, {n});\n",
                enum_name = enum_name,
                vname = vname.as_str(),
            ));
            if has_payload {
                let member = format!("{}_v", vname.as_str());
                let raw_payload = format!("({val_tmp}).payload.{member}");
                let payload_fields =
                    self.box_payload_fields(payload.as_ref().unwrap(), &raw_payload, names, out);
                let n = payload_fields.len();
                let fields_tmp = names.fresh("_ebox_fields");
                out.push_str(&format!("            zz_value {fields_tmp}[{n}];\n"));
                for (i, (fname, _)) in payload_fields.iter().enumerate() {
                    out.push_str(&format!(
                        "            {fields_tmp}[{i}] = zz_str_static(\"{fname}\");\n",
                    ));
                }
                out.push_str(&format!(
                    "            {obj_tmp} = zz_object_new(\"{enum_name}.{vname}\", {fields_tmp}, {n});\n",
                    enum_name = enum_name,
                    vname = vname.as_str(),
                ));
                for (fname, ctor) in &payload_fields {
                    out.push_str(&format!(
                        "            zz_object_set_field(&{obj_tmp}, \"{fname}\", {ctor});\n",
                    ));
                }
            } else {
                let n = 0;
                let fields_tmp = names.fresh("_ebox_fields");
                out.push_str(&format!("            zz_value {fields_tmp}[{n}];\n"));
                out.push_str(&format!(
                    "            {obj_tmp} = zz_object_new(\"{enum_name}.{vname}\", {fields_tmp}, {n});\n",
                    enum_name = enum_name,
                    vname = vname.as_str(),
                ));
            }
            out.push_str("            break;\n");
            out.push_str("        }\n");
        }
        out.push_str("    }\n");
        obj_tmp
    }

    /// Given a raw flat-payload field expression (e.g. `({scrut}).payload.Circle_v`)
    /// of checker type `ty`, emit any code needed to box it into a `zz_value` and
    /// return that `zz_value` expression. Scalar payloads are boxed with
    /// zz_int/zz_float/zz_bool; struct/enum payloads are boxed at runtime; anything
    /// else passes through (already a `zz_value`).
    fn box_flat_payload(
        &self,
        ty: &zz_checker::Type,
        field_expr: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        match ty {
            zz_checker::Type::Int => format!("zz_int({field_expr})"),
            zz_checker::Type::Float => format!("zz_float({field_expr})"),
            zz_checker::Type::Bool => format!("zz_bool({field_expr})"),
            zz_checker::Type::Struct(inner, _) => {
                if self.is_unboxed_struct(inner) {
                    self.box_raw_struct(inner, field_expr, names, out)
                } else {
                    field_expr.to_string()
                }
            }
            zz_checker::Type::Enum(name, _) => {
                if self.is_variable_enum(name) {
                    self.box_enum_value(field_expr, name, names, out)
                } else {
                    field_expr.to_string()
                }
            }
            _ => field_expr.to_string(),
        }
    }

    /// Box the payload of a variable-mode enum variant into one or more
    /// `zz_value` fields, mirroring fixed-mode construction (`value` for a
    /// single payload, `value0`/`value1`/… for tuple payloads). Returns
    /// `(field_name, boxed_expr)` pairs ready for `zz_object_set_field`.
    fn box_payload_fields(
        &self,
        ty: &zz_checker::Type,
        field_expr: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> Vec<(String, String)> {
        match ty {
            zz_checker::Type::Int => {
                vec![("value".to_string(), format!("zz_int({field_expr})"))]
            }
            zz_checker::Type::Float => {
                vec![("value".to_string(), format!("zz_float({field_expr})"))]
            }
            zz_checker::Type::Bool => {
                vec![("value".to_string(), format!("zz_bool({field_expr})"))]
            }
            zz_checker::Type::Tuple(ts) => ts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let fe = format!("({field_expr}).f{i}");
                    let ctor = match t {
                        zz_checker::Type::Int => format!("zz_int({fe})"),
                        zz_checker::Type::Float => format!("zz_float({fe})"),
                        zz_checker::Type::Bool => format!("zz_bool({fe})"),
                        zz_checker::Type::Struct(inner, _) => {
                            if self.is_unboxed_struct(inner) {
                                self.box_raw_struct(inner, &fe, names, out)
                            } else {
                                fe
                            }
                        }
                        zz_checker::Type::Enum(name, _) => {
                            if self.is_variable_enum(name) {
                                self.box_enum_value(&fe, name, names, out)
                            } else {
                                fe
                            }
                        }
                        _ => fe,
                    };
                    (format!("value{i}"), ctor)
                })
                .collect(),
            zz_checker::Type::Struct(inner, _) => {
                if self.is_unboxed_struct(inner) {
                    vec![(
                        "value".to_string(),
                        self.box_raw_struct(inner, field_expr, names, out),
                    )]
                } else {
                    vec![("value".to_string(), field_expr.to_string())]
                }
            }
            zz_checker::Type::Enum(name, _) => {
                if self.is_variable_enum(name) {
                    vec![(
                        "value".to_string(),
                        self.box_enum_value(field_expr, name, names, out),
                    )]
                } else {
                    vec![("value".to_string(), field_expr.to_string())]
                }
            }
            _ => vec![("value".to_string(), field_expr.to_string())],
        }
    }

    /// Look up the registered signature for enum `ename`. `ename` may be
    /// module-qualified (`vm_test.Shape`) while the table keys it either
    /// way; `resolve_enum` handles both.
    fn enum_sig(&self, ename: &str) -> Option<&zz_checker::EnumSig> {
        self.resolve_enum(ename)
    }

    /// Payload type of variant `variant` in enum `ename` (`None` for unit
    /// variants; `Some(Tuple(...))` for multi-field payloads).
    fn variant_payload_type(&self, ename: &str, variant: &str) -> Option<zz_checker::Type> {
        self.enum_sig(ename)
            .and_then(|s| {
                s.variants
                    .iter()
                    .find(|(v, _)| *v == variant)
                    .map(|(_, p)| p.clone())
            })
            .flatten()
    }

    /// Emit a field access using the checker's pre-computed field index
    /// (from `Resolution::FieldIndex`), avoiding a linear search through
    /// the struct's field list.
    fn emit_field_index(
        &self,
        obj: &Expr,
        name: &str,
        index: usize,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let obj_val = self.emit_expr(obj, names, out);
        // Determine if the object is an unboxed struct: direct C field
        // access (`({obj}).field`) vs boxed runtime access
        // (`zz_object_get_field(&obj, "field")`).
        let is_unboxed = match obj {
            Expr::Index { .. } => false,
            Expr::Ident { name: obj_name, .. } => names
                .lookup_type(obj_name)
                .map(|t| t.starts_with("zz_struct_"))
                .unwrap_or(false),
            Expr::StructInit { name: sname, .. } => self.is_unboxed_struct(sname),
            Expr::Field { .. } | Expr::Path { .. } | Expr::Paren { .. } => {
                let root_is_raw = {
                    let mut cur = obj;
                    loop {
                        match cur {
                            Expr::Paren { expr, .. } => cur = expr.as_ref(),
                            Expr::Field { obj: inner, .. } => cur = inner.as_ref(),
                            Expr::Path { parts, .. } => {
                                break parts
                                    .first()
                                    .and_then(|b| names.lookup_type(b))
                                    .map(|t| t.starts_with("zz_struct_"))
                                    .unwrap_or(false);
                            }
                            Expr::Ident { name: b, .. } => {
                                break names
                                    .lookup_type(b)
                                    .map(|t| t.starts_with("zz_struct_"))
                                    .unwrap_or(false);
                            }
                            Expr::StructInit { name: s, .. } => {
                                break self.is_unboxed_struct(s);
                            }
                            _ => break false,
                        }
                    }
                };
                if root_is_raw {
                    if let Some(zz_checker::Type::Struct(sname, _)) = self.ty_at(names, obj.span())
                    {
                        self.is_unboxed_struct(sname)
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
            _ => false,
        };
        if is_unboxed {
            // Unboxed struct: direct C field access. Use the pre-computed
            // field index to get the field C type without a linear search.
            let field_ctype = self.ty_at(names, obj.span()).and_then(|ot| match ot {
                zz_checker::Type::Struct(sname, _) => {
                    if let Some(sig) = self.tp.structs.get(sname) {
                        sig.fields.get(index).map(|(_, ft)| self.type_to_c(ft))
                    } else {
                        None
                    }
                }
                _ => None,
            });
            // Follow embedded chain for promoted fields.
            let raw = self
                .ty_at(names, obj.span())
                .and_then(|ot| match ot {
                    zz_checker::Type::Struct(sname, _) => self
                        .resolve_access_chain(sname, std::slice::from_ref(&name.to_string()))
                        .map(|(chain, _)| {
                            let mut acc = format!("({obj_val})");
                            for p in &chain {
                                acc = format!("({acc}).{p}");
                            }
                            acc
                        }),
                    _ => None,
                })
                .unwrap_or_else(|| format!("({obj_val}).{name}"));
            auto_box(&raw, field_ctype.as_deref())
        } else {
            // Boxed object: use runtime function.
            if let Expr::Ident { name: base, .. } = obj {
                if let Some(cid) = names.lookup(base).map(str::to_string) {
                    if is_simple_ident(&cid) {
                        return format!("zz_object_get_field(&{cid}, \"{name}\")");
                    }
                }
            }
            if matches!(obj, Expr::Ident { .. }) && is_simple_ident(&obj_val) {
                format!("zz_object_get_field(&{obj_val}, \"{name}\")")
            } else {
                let tmp = names.fresh("_field_obj");
                out.push_str(&format!("    zz_value {tmp} = {obj_val};\n"));
                format!("zz_object_get_field(&{tmp}, \"{name}\")")
            }
        }
    }

    /// Lower a struct literal, distributing flattened (promoted) fields
    /// into embedded sub-objects (`User{id: 1, age: 2}` fills `Base.id`).
    /// Literals without flattened fields keep the historical emission
    /// exactly (evaluation order included).
    pub(crate) fn emit_struct_init(
        &self,
        sname: &str,
        fields: &[(String, Expr)],
        span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        // Canonicalize selective-import aliases (`Product` →
        // `product.Product`) so the emitted C type matches the
        // HIR-declared slot type (the checker canonicalizes the same
        // way). Miss-only with a structs membership guard, so local
        // structs and func-name collisions are unaffected.
        let resolved;
        let sname: &str = if let Some(q) = self.import_fn_aliases.get(sname) {
            if self.tp.structs.contains_key(q) {
                resolved = q.clone();
                &resolved
            } else {
                sname
            }
        } else {
            sname
        };
        let all_direct = self.tp.structs.get(sname).is_some_and(|sig| {
            fields
                .iter()
                .all(|(fname, _)| sig.fields.iter().any(|(n, _)| n == fname))
        });
        if all_direct {
            return self.emit_struct_init_direct(sname, fields, span, names, out);
        }
        let entries: Vec<(Vec<String>, &Expr)> = fields
            .iter()
            .map(|(fname, fexpr)| (self.literal_field_path(sname, fname), fexpr))
            .collect();
        self.emit_struct_lit(sname, &entries, span, names, out, false)
    }

    /// Historical struct-literal emission for literals whose fields are all
    /// direct (no flattening): unboxed C literals or boxed runtime objects.
    fn emit_struct_init_direct(
        &self,
        name: &str,
        fields: &[(String, Expr)],
        span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        // Check if this struct is unboxed
        if self.is_unboxed_struct(name) {
            let c_type = self.struct_c_type(name);
            let mut field_inits = Vec::new();
            for (field_name, field_expr) in fields {
                let field_val = self.emit_expr(field_expr, names, out);
                // Check if the field type is scalar
                if let Some(sig) = self.tp.structs.get(name) {
                    if let Some((_, field_type)) = sig.fields.iter().find(|(n, _)| n == field_name)
                    {
                        // Scalar fields arrive boxed (`zz_int(1)`, call
                        // results) or raw (locals, arithmetic) depending on
                        // the producer — extract `.i`/`.f`/`.b` only from
                        // boxed forms, otherwise use the raw value as-is.
                        // (Unconditional extraction miscompiles
                        // `Box{v: i}` for raw `i` as `(i).i`.)
                        let ident = match field_expr {
                            Expr::Ident { name, .. } => Some(name.as_str()),
                            _ => None,
                        };
                        let raw = crate::context::emitted_is_raw_scalar(&field_val, names, ident);
                        let final_val = match field_type {
                            zz_checker::Type::Int if !raw => format!("({field_val}).i"),
                            zz_checker::Type::Float if !raw => format!("({field_val}).f"),
                            zz_checker::Type::Bool if !raw => format!("({field_val}).b"),
                            _ => field_val,
                        };
                        field_inits.push(format!(".{field_name} = {final_val}"));
                    } else {
                        field_inits.push(format!(".{field_name} = {field_val}"));
                    }
                } else {
                    field_inits.push(format!(".{field_name} = {field_val}"));
                }
            }
            format!("({c_type}){{ {}}}", field_inits.join(", "))
        } else {
            // Boxed struct: use zz_object_new + zz_object_set_field
            let sig = match self.tp.structs.get(name) {
                Some(s) => s,
                None => return "zz_unit()".to_string(),
            };
            let n = sig.fields.len();
            let obj_tmp = names.fresh("__obj");
            // Build field_names array: interned strings for each field name
            let names_arr_tmp = names.fresh("__field_names");
            out.push_str(&format!("    zz_value {names_arr_tmp}[{n}];\n"));
            for (i, (fname, _)) in sig.fields.iter().enumerate() {
                out.push_str(&format!(
                    "    {names_arr_tmp}[{i}] = zz_str_static(\"{fname}\");\n",
                ));
            }
            // Create the object: route to the arena when the struct is
            // classified non-escaping, otherwise heap-allocate.
            let obj_ctor = match self.arena_for(span) {
                Some(arena) => {
                    format!("zz_object_new_arena(\"{name}\", {names_arr_tmp}, {n}, &{arena})")
                }
                None => format!("zz_object_new(\"{name}\", {names_arr_tmp}, {n})"),
            };
            out.push_str(&format!("    zz_value {obj_tmp} = {obj_ctor};\n"));
            // Set each field from the StructInit's fields list
            for (fname, fexpr) in fields {
                // An unboxed struct value stored in a boxed parent must be
                // boxed into a runtime object first (a raw C struct is not
                // a `zz_value`).
                let for_boxing = sig
                    .fields
                    .iter()
                    .find(|(n, _)| n == fname)
                    .and_then(|(_, ft)| match ft {
                        zz_checker::Type::Struct(inner, _) if self.is_unboxed_struct(inner) => {
                            Some(inner.clone())
                        }
                        _ => None,
                    });
                if let Some(inner) = for_boxing {
                    let child = self.emit_boxed_value(&inner, fexpr, names, out);
                    out.push_str(&format!(
                        "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {child});\n",
                    ));
                    continue;
                }
                // `zz_object_set_field` retains the value.
                self.fmt_borrow.set(true);
                let fval = self.emit_expr(fexpr, names, out);
                // Box the field value if it's a scalar type. The boxer
                // sees the source expression (not just the emitted text)
                // so already-boxed values (params, calls) pass through
                // instead of being re-wrapped (C type error).
                let boxed_fval =
                    if let Some((_, field_type)) = sig.fields.iter().find(|(n, _)| n == fname) {
                        self.box_struct_field_expr(fexpr, fval, field_type, names)
                    } else {
                        fval
                    };
                out.push_str(&format!(
                    "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {boxed_fval});\n",
                ));
            }
            obj_tmp
        }
    }

    /// Box an unboxed-struct-typed value into a runtime `ZZ_OBJECT` so it
    /// can be stored inside a boxed parent (e.g. an embedded all-scalar
    /// struct inside a struct holding strings). Literals lower
    /// field-by-field; any other expression is read member-wise through
    /// synthesized field accesses.
    pub(crate) fn emit_boxed_value(
        &self,
        sname: &str,
        value: &Expr,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let span = value.span();
        if let Expr::StructInit { fields, .. } = value {
            let entries: Vec<(Vec<String>, &Expr)> = fields
                .iter()
                .map(|(fname, fexpr)| (self.literal_field_path(sname, fname), fexpr))
                .collect();
            return self.emit_struct_lit(sname, &entries, span, names, out, true);
        }
        let sig_fields: Vec<(String, zz_checker::Type)> = self
            .tp
            .structs
            .get(sname)
            .map(|s| s.fields.clone())
            .unwrap_or_default();
        let n = sig_fields.len();
        let obj_tmp = names.fresh("__obj");
        let names_arr_tmp = names.fresh("__field_names");
        out.push_str(&format!("    zz_value {names_arr_tmp}[{n}];\n"));
        for (i, (fname, _)) in sig_fields.iter().enumerate() {
            out.push_str(&format!(
                "    {names_arr_tmp}[{i}] = zz_str_static(\"{fname}\");\n",
            ));
        }
        // Create the object: route to the arena when classified non-escaping.
        let obj_ctor = match self.arena_for(span) {
            Some(arena) => {
                format!("zz_object_new_arena(\"{sname}\", {names_arr_tmp}, {n}, &{arena})")
            }
            None => format!("zz_object_new(\"{sname}\", {names_arr_tmp}, {n})"),
        };
        out.push_str(&format!("    zz_value {obj_tmp} = {obj_ctor};\n"));
        for (fname, fty) in &sig_fields {
            let access = Expr::Field {
                obj: Box::new(value.clone()),
                name: fname.clone(),
                span: value.span(),
                node_id: zz_frontend::ast::NodeId::default(),
            };
            if let zz_checker::Type::Struct(inner, _) = fty {
                if self.is_unboxed_struct(inner) {
                    let child = self.emit_boxed_value(inner, &access, names, out);
                    out.push_str(&format!(
                        "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {child});\n",
                    ));
                    continue;
                }
            }
            // `zz_object_set_field` retains the value.
            self.fmt_borrow.set(true);
            let fval = self.emit_expr(&access, names, out);
            let boxed = self.box_struct_field_expr(&access, fval, fty, names);
            out.push_str(&format!(
                "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {boxed});\n",
            ));
        }
        obj_tmp
    }

    /// Recursive struct-literal emission over concrete paths. `entries` maps
    /// a concrete path (`[Base, id]`) to its value expression. Only used
    /// for literals with flattened fields; the checker guarantees every
    /// entry resolves and every required leaf is covered.
    fn emit_struct_lit(
        &self,
        sname: &str,
        entries: &[(Vec<String>, &Expr)],
        span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
        force_boxed: bool,
    ) -> String {
        let sig_fields: Vec<(String, zz_checker::Type)> = self
            .tp
            .structs
            .get(sname)
            .map(|s| s.fields.clone())
            .unwrap_or_default();
        if sig_fields.is_empty() {
            return "zz_unit()".to_string();
        }
        // `force_boxed` renders an unboxed struct as a runtime object so it
        // can be stored inside a boxed parent (see `emit_boxed_value`).
        if self.is_unboxed_struct(sname) && !force_boxed {
            let c_type = self.struct_c_type(sname);
            let mut field_inits = Vec::new();
            for (fname, fty) in &sig_fields {
                if let Some((_, fexpr)) =
                    entries.iter().find(|(p, _)| p.len() == 1 && &p[0] == fname)
                {
                    let field_val = self.emit_expr(fexpr, names, out);
                    let final_val = match fty {
                        zz_checker::Type::Int => format!("({field_val}).i"),
                        zz_checker::Type::Float => format!("({field_val}).f"),
                        zz_checker::Type::Bool => format!("({field_val}).b"),
                        _ => field_val,
                    };
                    field_inits.push(format!(".{fname} = {final_val}"));
                } else if let zz_checker::Type::Struct(inner, _) = fty {
                    let child: Vec<(Vec<String>, &Expr)> = entries
                        .iter()
                        .filter(|(p, _)| p.len() > 1 && &p[0] == fname)
                        .map(|(p, e)| (p[1..].to_vec(), *e))
                        .collect();
                    if !child.is_empty() {
                        let child_val =
                            self.emit_struct_lit(inner, &child, span, names, out, false);
                        field_inits.push(format!(".{fname} = {child_val}"));
                    }
                    // Otherwise missing (rejected by the checker) — C
                    // designated initializers zero-fill the rest.
                }
            }
            format!("({c_type}){{ {}}}", field_inits.join(", "))
        } else {
            // Boxed struct: nested objects are built into temps, then set.
            let n = sig_fields.len();
            let obj_tmp = names.fresh("__obj");
            let names_arr_tmp = names.fresh("__field_names");
            out.push_str(&format!("    zz_value {names_arr_tmp}[{n}];\n"));
            for (i, (fname, _)) in sig_fields.iter().enumerate() {
                out.push_str(&format!(
                    "    {names_arr_tmp}[{i}] = zz_str_static(\"{fname}\");\n",
                ));
            }
            // Create the object: route to the arena when classified non-escaping.
            let obj_ctor = match self.arena_for(span) {
                Some(arena) => {
                    format!("zz_object_new_arena(\"{sname}\", {names_arr_tmp}, {n}, &{arena})")
                }
                None => format!("zz_object_new(\"{sname}\", {names_arr_tmp}, {n})"),
            };
            out.push_str(&format!("    zz_value {obj_tmp} = {obj_ctor};\n",));
            for (fname, fty) in &sig_fields {
                if let Some((_, fexpr)) =
                    entries.iter().find(|(p, _)| p.len() == 1 && &p[0] == fname)
                {
                    // An unboxed struct value stored in a boxed parent must
                    // be boxed into a runtime object first.
                    if let zz_checker::Type::Struct(inner, _) = fty {
                        if self.is_unboxed_struct(inner) {
                            let child = self.emit_boxed_value(inner, fexpr, names, out);
                            out.push_str(&format!(
                                "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {child});\n",
                            ));
                            continue;
                        }
                    }
                    // `zz_object_set_field` retains the value.
                    self.fmt_borrow.set(true);
                    let fval = self.emit_expr(fexpr, names, out);
                    let boxed_fval = self.box_struct_field_expr(fexpr, fval, fty, names);
                    out.push_str(&format!(
                        "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {boxed_fval});\n",
                    ));
                } else if let zz_checker::Type::Struct(inner, _) = fty {
                    let child: Vec<(Vec<String>, &Expr)> = entries
                        .iter()
                        .filter(|(p, _)| p.len() > 1 && &p[0] == fname)
                        .map(|(p, e)| (p[1..].to_vec(), *e))
                        .collect();
                    if !child.is_empty() {
                        let child_val = self.emit_struct_lit(inner, &child, span, names, out, true);
                        out.push_str(&format!(
                            "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {child_val});\n",
                        ));
                    }
                }
            }
            obj_tmp
        }
    }

    /// Resolve a free function for `Field`-callee method syntax
    /// (`recv.method()` where the receiver is not a bare local).
    /// Mirrors the checker's `Struct(sname)` → `{ns}.{method}` fallback
    /// order: bare name, `{ns}.{method}` (when the struct name is
    /// namespaced), unique `*.{method}` suffix, bare native. Returns
    /// `None` when nothing resolves — callers then keep the old
    /// `(method, None)` fallthrough.
    /// Func-typed struct field call (`e.run(...)` where `run: func...`):
    /// not a method — the field holds a first-class function the call
    /// invokes as a value (`zz_call_closure`), mirroring the checker's
    /// type-driven callee resolution and the VM (#385: collections
    /// `Entry{name, run}` structs depend on this). Walks the receiver
    /// path through struct field types; the leaf field must be `Func`.
    /// `false` for methods, natives, and plain paths (which keep the
    /// existing dispatch below).
    fn is_func_field_call(&self, parts: &[String], names: &NameCtx) -> bool {
        if parts.len() < 2 {
            return false;
        }
        let head = &parts[0];
        if names.lookup(head).is_none() {
            return false;
        }
        let mut cur = match names.checker_types.get(head) {
            Some(t) => t.clone(),
            None => return false,
        };
        for seg in &parts[1..parts.len() - 1] {
            let sname = match &cur {
                zz_checker::Type::Struct(s, _) => s.clone(),
                _ => return false,
            };
            let bare = sname.rsplit('.').next().unwrap_or(&sname).to_string();
            let field_ty = self
                .tp
                .structs
                .get(&sname)
                .or_else(|| self.tp.structs.get(&bare))
                .and_then(|sig| sig.fields.iter().find(|(n, _)| n == seg))
                .map(|(_, t)| t.clone());
            match field_ty {
                Some(t) => cur = t,
                None => return false,
            }
        }
        // Leaf: `method` must be a Func-typed field of a struct.
        // (Direct fields only; promoted func fields keep the old path.)
        let sname = match &cur {
            zz_checker::Type::Struct(s, _) => s.clone(),
            _ => return false,
        };
        let Some(method) = parts.last() else {
            return false;
        };
        let bare = sname.rsplit('.').next().unwrap_or(&sname).to_string();
        self.tp
            .structs
            .get(&sname)
            .or_else(|| self.tp.structs.get(&bare))
            .and_then(|sig| sig.fields.iter().find(|(n, _)| n == method))
            .is_some_and(|(_, t)| matches!(t, zz_checker::Type::Func(_, _)))
    }

    /// Callee-shape wrapper over [`Self::is_func_field_call`]: accepts the
    /// `Path` and `Field` callee forms (the parser emits the former;
    /// lowering synthesizes the latter).
    fn is_func_field_callee(&self, callee: &Expr, names: &NameCtx) -> bool {
        match callee {
            Expr::Path { parts, .. } => self.is_func_field_call(parts, names),
            Expr::Field {
                obj, name: method, ..
            } => match obj.as_ref() {
                Expr::Ident { name, .. } => {
                    self.is_func_field_call(&[name.clone(), method.clone()], names)
                }
                Expr::Path { parts, .. } => {
                    let mut p = parts.clone();
                    p.push(method.clone());
                    self.is_func_field_call(&p, names)
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Sentinel callee name for func-typed struct field calls. Resolves
    /// to nothing downstream (every use is a miss-guarded table lookup),
    /// so emission always reaches the indirect-closure path, which
    /// evaluates the field read and emits `zz_call_closure`. The NUL byte
    /// keeps it unforgeable: no ZZ identifier (and hence no real func,
    /// native, or specialization key) can contain it.
    const FUNC_FIELD_CNAME: &'static str = "\0funfield";

    /// Whether a callgraph name is a spelling this backend can really
    /// call: a definition in the program or an embedded-C/Rust native
    /// impl (checked under the name and its `std.`-qualified twin — the
    /// callgraph records native candidates std-qualified).
    ///
    /// `reachable_funcs` also carries ghost candidates: the callgraph
    /// records `<recv-ns>.<method>` for every receiver type because the
    /// IR keeps method calls generic (`callmethod "len"`), so a `str.len`
    /// entry can exist in a program that never defines or implements that
    /// spelling (#521).
    fn is_real_callee(&self, name: &str) -> bool {
        let twin = match name.strip_prefix("std.") {
            Some(bare) => bare.to_string(),
            None => format!("std.{name}"),
        };
        self.tp.funcs.contains_key(name)
            || native_supported(name)
            || self.tp.funcs.contains_key(&twin)
            || native_supported(&twin)
    }

    /// Map a `zz_checker::Type` to its method-dispatch namespace string
    /// (`str`→`str`, `int`→`int`, `Array`→`vec`, etc.). Returns `None` for
    /// types that don't have a method namespace (e.g. scalars not in a
    /// namespace, unit, etc.).
    fn ns_for_ty(ty: Option<zz_checker::Type>) -> Option<&'static str> {
        match ty {
            Some(zz_checker::Type::Str) => Some("str"),
            Some(zz_checker::Type::Int) => Some("int"),
            Some(zz_checker::Type::Array(_)) => Some("vec"),
            Some(zz_checker::Type::Dict(_, _)) => Some("dict"),
            Some(zz_checker::Type::Option(_)) => Some("option"),
            Some(zz_checker::Type::Result(_, _)) => Some("result"),
            Some(zz_checker::Type::Db) => Some("sqlz"),
            Some(zz_checker::Type::TcpStream | zz_checker::Type::TcpListener) => Some("net"),
            Some(
                zz_checker::Type::HttpServer
                | zz_checker::Type::Response
                | zz_checker::Type::HttpRequest,
            ) => Some("http"),
            Some(zz_checker::Type::Json) => Some("json"),
            Some(zz_checker::Type::Bytes) => Some("bytes"),
            Some(zz_checker::Type::Chan) => Some("chan"),
            Some(zz_checker::Type::Opaque(tag)) => Some(intern_tag(&tag)),
            _ => None,
        }
    }

    /// Map a raw C type string to its method-dispatch namespace when the
    /// spelling is unambiguous. Only unboxed scalars qualify (`int64_t`);
    /// every composite is boxed as `zz_value`, so it must be resolved from
    /// a checker type instead.
    fn ns_for_ctype(ctype: &str) -> Option<&'static str> {
        match ctype {
            "int64_t" => Some("int"),
            _ => None,
        }
    }

    /// Resolve the receiver variable's method-dispatch namespace.
    ///
    /// Top-level module bindings are keyed by their qualified spelling
    /// (`extension_methods.x`) in `tp.bindings`, `names.checker_types`,
    /// and the module-global list, while function-local bindings use the
    /// bare spelling (`x`). Try both, and consult each source in order of
    /// fidelity: the checker's resolved binding type, the NameCtx checker
    /// type recorded at `Decl`, the module-global C type, then the C type
    /// in the names stack.
    fn receiver_type_ns(&self, names: &NameCtx, name: &str) -> Option<&'static str> {
        let bare = name.rsplit('.').next().unwrap_or(name);
        for key in [name, bare] {
            if let Some(ns) = Self::ns_for_ty(self.tp.bindings.get(key).cloned()) {
                return Some(ns);
            }
            if let Some(ns) = Self::ns_for_ty(names.checker_types.get(key).cloned()) {
                return Some(ns);
            }
            if let Some((_, _, ctype, _)) = self.global_list.iter().find(|(n, _, _, _)| n == key) {
                if let Some(ns) = Self::ns_for_ctype(ctype) {
                    return Some(ns);
                }
            }
            if let Some(ns) = names.lookup_type(key).and_then(Self::ns_for_ctype) {
                return Some(ns);
            }
        }
        None
    }

    /// Whether this backend can actually call the `<ns>.<method>`
    /// spelling.
    ///
    /// Reachability alone is not evidence that a spelling exists: the
    /// callgraph records a candidate for every receiver type (the IR
    /// keeps method calls generic — `callmethod "len"` — and resolves
    /// them by value at run time), so a `str` receiver always produces a
    /// `str.len` edge even though no such native exists — the generic
    /// `len` builtin covers strings. Selecting that ghost spelling
    /// emitted the loud ``native `str.len` is not implemented`` stub for
    /// programs the VM runs, and dropped the receiver expression with it
    /// (#521).
    fn ns_method_usable(&self, ns: &str, method: &str) -> bool {
        let cand = format!("{ns}.{method}");
        native_supported(&cand) || self.tp.funcs.contains_key(&cand)
    }

    /// Spelling for a receiver-typed method call (`s.len()`, `b.len()`).
    ///
    /// The checker resolves dot-calls bare-first (the receiver-type
    /// namespace is consulted only when the bare name has no signature)
    /// and the IR keeps the call generic, so when the namespace spelling
    /// is unusable (see [`Self::ns_method_usable`]) the bare callable of
    /// matching arity is the call the program means. Anything else keeps
    /// the namespace spelling, whose ZZ body — or loud missing-native
    /// stub — is handled downstream.
    fn method_spelling(&self, ns: &str, method: &str, nvalues: usize) -> String {
        if self.ns_method_usable(ns, method) {
            return format!("{ns}.{method}");
        }
        if self.tp.funcs.contains_key(method)
            || (native_supported(method) && native_arity(method) == Some(nvalues))
        {
            return method.to_string();
        }
        format!("{ns}.{method}")
    }

    fn field_free_target(&self, method: &str, sname: Option<&str>) -> Option<String> {
        // Bare names count only with a real definition: reachable_funcs
        // can hold phantom short names (the callgraph records
        // Field-callee method tails unqualified), and resolving to one
        // drops the call to unit downstream where tp.funcs/native_impl
        // know nothing under that spelling.
        if self.tp.funcs.contains_key(method) {
            return Some(method.to_string());
        }
        if let Some(s) = sname {
            if let Some((ns, _)) = s.rsplit_once('.') {
                let cand = format!("{ns}.{method}");
                if self.reachable_funcs.contains(&cand) || self.tp.funcs.contains_key(&cand) {
                    return Some(cand);
                }
            }
        }
        let suffix = format!(".{method}");
        let mut hits: Vec<&String> = self
            .reachable_funcs
            .iter()
            .filter(|f| f.ends_with(&suffix))
            .collect();
        for k in self.tp.funcs.keys() {
            if k.ends_with(&suffix) && !hits.contains(&k) {
                hits.push(k);
            }
        }
        hits.retain(|h| self.is_real_callee(h));
        hits.sort_unstable();
        hits.dedup();
        if hits.len() == 1 {
            return Some(hits[0].clone());
        }
        // Same-suffix spellings that lower to one native impl
        // (`vec.push`/`std.vec.push` → `zz_vec_push`) are not ambiguous:
        // either spelling emits identical code. Without this, any method
        // whose free function has a `std.`-qualified twin (resolved
        // through this fallback, e.g. receiver chains like `b.cmds.push`)
        // fell through to a bogus direct call. Distinct impls stay
        // unresolved (loud fallback downstream, never a guess).
        if hits.len() > 1 {
            let mut impls: Vec<Option<&str>> = hits
                .iter()
                .map(|h| native_impl(h).or_else(|| ffi_impl(h)))
                .collect();
            impls.sort_unstable();
            impls.dedup();
            if impls.len() == 1 {
                // Prefer the unqualified spelling (matches free-form
                // lowering); any choice is code-identical here.
                if let Some(bare) = hits.iter().find(|h| !h.starts_with("std.")) {
                    return Some((*bare).clone());
                }
                return Some(hits[0].clone());
            }
        }
        if self.reachable_natives.contains(method) || native_supported(method) {
            return Some(method.to_string());
        }
        None
    }

    /// Box a resolved plain function as a first-class value, or `None`.
    /// Only non-generic, non-extern functions with an emitted definition
    /// qualify: generics are rejected by the checker, externs need a C ABI
    /// neither of which a value can carry. Impl methods are boxed with
    /// `zz_func_of_static_method` so decorators/higher-order calls can
    /// receive them as values (self extracted from args[0] at call time).
    fn static_func_value(&self, name: &str) -> Option<String> {
        if !self.is_body_backed_func(name) {
            return None;
        }
        if self.is_impl_method(name) {
            Some(format!("zz_func_of_static_method(&zz_fn_{})", mangle(name)))
        } else {
            Some(format!("zz_func_of_static(&zz_fn_{})", mangle(name)))
        }
    }

    /// True when `name` is a real, non-generic, non-extern function *with an
    /// emitted definition*. `tp.funcs` also holds constants (`math.PI`) and
    /// module exports without a body; boxing those would reference a symbol
    /// that does not exist (`undefined reference to zz_fn_math__PI`).
    fn is_body_backed_func(&self, name: &str) -> bool {
        match self.tp.funcs.get(name) {
            Some(sig) if sig.generics.is_empty() && !sig.is_extern => {
                self.find_func_def(name).is_some()
            }
            _ => false,
        }
    }

    /// Resolve a bare function reference (`f := join`): selective-import
    /// canonical first (plus its `std.`-stripped form, which is where
    /// stdlib bodies live), then the bare spelling itself. First
    /// body-backed hit wins.
    fn static_func_value_ident(&self, name: &str) -> Option<String> {
        let mut cands = Vec::new();
        if let Some(canon) = self.import_fn_aliases.get(name) {
            cands.push(canon.clone());
            if let Some(stripped) = canon.strip_prefix("std.") {
                cands.push(stripped.to_string());
            }
        }
        cands.push(name.to_string());
        cands.into_iter().find_map(|c| self.static_func_value(&c))
    }

    /// Resolve a path function reference (`f := ns.func`): the spelling
    /// itself, then import-alias and `std.`-stripped canonicals — the
    /// same candidate rule as call lowering (values have no receiver,
    /// so no method dispatch applies). First body-backed hit wins.
    fn static_func_value_path(&self, parts: &[String]) -> Option<String> {
        let joined = parts.join(".");
        let mut cands = vec![joined.clone()];
        if parts.len() >= 2 {
            if let Some(head) = self.import_ns_aliases.get(&parts[0]) {
                let resolved = format!("{head}.{}", parts[1..].join("."));
                cands.push(resolved.clone());
                if let Some(stripped) = resolved.strip_prefix("std.") {
                    cands.push(stripped.to_string());
                }
            }
            if let Some(stripped) = joined.strip_prefix("std.") {
                cands.push(stripped.to_string());
            }
            // Impl methods are stored under `Type.method`, not `module.Type.method`.
            // Try stripping the module prefix so `mod.Box.method` resolves to
            // `Box.method` in `tp.funcs`.
            if parts.len() >= 3 {
                cands.push(parts[1..].join("."));
            }
        }
        // The matching candidate *is* the `tp.funcs` key and therefore the
        // emitted symbol (`emit_function` mangles that key) — mangle it, not
        // the written spelling. Impl methods take `self` separately; use the
        // method thunk only for the `{Type}.{method}` shape the emitter also
        // recognizes (module-qualified impls emit plain `args[0] == self`).
        let found = cands.iter().find(|c| self.is_body_backed_func(c))?;
        let prefix = if self.is_impl_method(found) {
            "zz_func_of_static_method"
        } else {
            "zz_func_of_static"
        };
        Some(format!("{prefix}(&zz_fn_{})", mangle(found)))
    }

    /// Box a struct field value for `zz_object_set_field` given the field
    /// expression, its emitted form, and its declared type. Scalar-typed
    /// fields route through [`box_scalar_operand`], which boxes raw C
    /// scalars (`zz_int/float/bool(...)`) but passes already-boxed values
    /// (params, calls, boxed locals) through untouched. The old
    /// string-sniffing boxer re-wrapped boxed values (`zz_bool(zz_clone(v))`
    /// — a C type error) whenever the value wasn't literally prefixed.
    fn box_struct_field_expr(
        &self,
        fexpr: &Expr,
        fval: String,
        fty: &zz_checker::Type,
        _names: &NameCtx,
    ) -> String {
        // If emit_expr already produced a boxed zz_value (e.g.
        // zz_object_get_field for a field on a boxed object, or
        // zz_float/zz_int for a raw scalar), pass it through to avoid
        // double boxing.
        if fval.starts_with("zz_") {
            return fval;
        }
        // A state binding read always produces a zz_value (e.g. temp `_s2`);
        // its emitted text doesn't start with `zz_`, so sniff the source.
        // Wrapping a zz_value in `zz_int()` is a C type error.
        if let Expr::Ident { name, .. } = fexpr {
            if self.state_set.contains(name) {
                return fval;
            }
        }
        match fty {
            zz_checker::Type::Int => format!("zz_int({fval})"),
            zz_checker::Type::Float => format!("zz_float({fval})"),
            zz_checker::Type::Bool => format!("zz_bool({fval})"),
            _ => fval,
        }
    }

    /// Un-mangled struct name when `e` lowers to a raw (unboxed) C struct
    /// value: struct literals of unboxed type plus Ident/Path/Field shapes
    /// rooted at raw values (see `unboxed_struct_of_expr`). Calls, indexes,
    /// arrays, blocks, etc. lower boxed and yield `None`.
    pub(crate) fn struct_box_name(&self, e: &Expr, names: &NameCtx) -> Option<String> {
        if let Expr::StructInit { name, .. } = e {
            if self.is_unboxed_struct(name) {
                return Some(name.clone());
            }
            return None;
        }
        self.unboxed_struct_of_expr(e, names)
    }

    /// Box an already-emitted raw struct expression (`(v0)`, `(lit)`, …)
    /// into a runtime `ZZ_OBJECT` so `zz_binop`/`zz_truthy` receive a
    /// `zz_value`. Raw producers (locals, literals, field reads) are pure,
    /// so reusing the emitted text per field is side-effect free. The
    /// emitted operand itself is left untouched (no re-emission).
    pub(crate) fn box_raw_struct(
        &self,
        sname: &str,
        raw: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let sig_fields: Vec<(String, zz_checker::Type)> = self
            .tp
            .structs
            .get(sname)
            .map(|s| s.fields.clone())
            .unwrap_or_default();
        if sig_fields.is_empty() {
            return "zz_unit()".to_string();
        }
        let n = sig_fields.len();
        let obj_tmp = names.fresh("__eqobj");
        let names_arr_tmp = names.fresh("__eqfields");
        out.push_str(&format!("    zz_value {names_arr_tmp}[{n}];\n"));
        for (i, (fname, _)) in sig_fields.iter().enumerate() {
            out.push_str(&format!(
                "    {names_arr_tmp}[{i}] = zz_str_static(\"{fname}\");\n",
            ));
        }
        out.push_str(&format!(
            "    zz_value {obj_tmp} = zz_object_new(\"{sname}\", {names_arr_tmp}, {n});\n",
        ));
        for (fname, fty) in &sig_fields {
            // Follow embedded promotion when the field lives in a base
            // struct (`u.id` → `(u).Base.id`).
            let chain = self
                .resolve_access_chain(sname, std::slice::from_ref(fname))
                .map(|(c, _)| c)
                .unwrap_or_else(|| vec![fname.clone()]);
            let mut acc = format!("({raw})");
            for p in &chain {
                acc = format!("({acc}).{p}");
            }
            let boxed = match fty {
                zz_checker::Type::Int => format!("zz_int({acc})"),
                zz_checker::Type::Float => format!("zz_float({acc})"),
                zz_checker::Type::Bool => format!("zz_bool({acc})"),
                zz_checker::Type::Struct(inner, _) if self.is_unboxed_struct(inner) => {
                    self.box_raw_struct(inner, &acc, names, out)
                }
                _ => format!("zz_clone({acc})"),
            };
            out.push_str(&format!(
                "    zz_object_set_field(&{obj_tmp}, \"{fname}\", {boxed});\n",
            ));
        }
        obj_tmp
    }

    /// Unbox a boxed struct `zz_value` (`boxed`, a `zz_object`) into a raw
    /// unboxed C struct lvalue (`raw`, e.g. `zz_struct_ns__Box`). Emits one
    /// field extraction per declared field: `zz_object_get_field` yields an
    /// owned `zz_value`, whose scalar payload (`.i`/`.f`/`.b`) fills the raw
    /// field. Nested unboxed structs recurse through a field temp. Only
    /// called for unboxed struct types (all fields scalar or nested
    /// unboxed), so every field has a known scalar extraction.
    pub(crate) fn emit_unbox_struct(
        &self,
        sname: &str,
        boxed: &str,
        raw: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) {
        let fields: Vec<(String, zz_checker::Type)> = self
            .tp
            .structs
            .get(sname)
            .map(|s| s.fields.clone())
            .unwrap_or_default();
        for (fname, fty) in &fields {
            // Follow embedded promotion when the field lives in a base
            // struct (`u.id` → `(u).Base.id`).
            let chain = self
                .resolve_access_chain(sname, std::slice::from_ref(fname))
                .map(|(c, _)| c)
                .unwrap_or_else(|| vec![fname.clone()]);
            let mut acc = format!("({raw})");
            for p in &chain {
                acc = format!("({acc}).{p}");
            }
            match fty {
                zz_checker::Type::Int => {
                    out.push_str(&format!(
                        "    {acc} = zz_object_get_field(&{boxed}, \"{fname}\").i;\n"
                    ));
                }
                zz_checker::Type::Float => {
                    out.push_str(&format!(
                        "    {acc} = zz_object_get_field(&{boxed}, \"{fname}\").f;\n"
                    ));
                }
                zz_checker::Type::Bool => {
                    out.push_str(&format!(
                        "    {acc} = zz_object_get_field(&{boxed}, \"{fname}\").b;\n"
                    ));
                }
                zz_checker::Type::Struct(inner, _) if self.is_unboxed_struct(inner) => {
                    let ftmp = names.fresh("_unbox_f");
                    out.push_str(&format!(
                        "    zz_value {ftmp} = zz_object_get_field(&{boxed}, \"{fname}\");\n"
                    ));
                    // Nested boxed object → raw nested struct temp, then copy.
                    let ntmp = names.fresh("_unbox_n");
                    let nctype = format!("zz_struct_{}", mangle(inner));
                    out.push_str(&format!("    {nctype} {ntmp};\n"));
                    self.emit_unbox_struct(inner, &ftmp, &ntmp, names, out);
                    out.push_str(&format!("    {acc} = {ntmp};\n"));
                }
                _ => {}
            }
        }
    }

    /// Box a binary operand that lowers to a raw unboxed struct into a
    /// runtime object; pass through everything else unchanged. `emitted`
    /// is the already scalar-boxed operand text (identity for structs).
    pub(crate) fn box_struct_operand(
        &self,
        e: &Expr,
        emitted: String,
        raw: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        if let Some(sname) = self.struct_box_name(e, names) {
            self.box_raw_struct(&sname, raw, names, out)
        } else {
            emitted
        }
    }

    /// Void-statement `base.field.push(e)`: route through the take helper.
    /// The generic void shape appends to the receiver *value* temp, so the
    /// result is lost for field receivers (silent no-op). The take helper
    /// does get+push+set against the base slot internally. Returns the
    /// replacement expression, or `None` to keep the old shape (deeper
    /// chains, captures, green bodies, unboxed bases).
    fn void_field_push_take(
        &self,
        method_receiver: &Option<Expr>,
        arg_items: &[String],
        names: &mut NameCtx,
    ) -> Option<String> {
        if self.green_active() {
            return None;
        }
        if arg_items.len() != 2 {
            return None;
        }
        let recv = method_receiver.as_ref()?;
        let (base, field) = match recv {
            Expr::Path { parts, .. } if parts.len() == 2 => (parts[0].clone(), parts[1].clone()),
            Expr::Field { obj, name, .. } => match obj.as_ref() {
                Expr::Ident { name: b, .. } => (b.clone(), name.clone()),
                _ => return None,
            },
            _ => return None,
        };
        if names.cap_deref.contains_key(&base) {
            return None;
        }
        let cid = names.lookup(&base)?.to_string();
        if names
            .lookup_type(&base)
            .map(|ty| ty.starts_with("zz_struct_"))
            .unwrap_or(false)
        {
            return None;
        }
        let elem = arg_items.get(1)?.clone();
        let err = names.fresh("_e");
        Some(format!(
            "({{ int {err} = 0; zz_object_push_field_take(&{cid}, \"{field}\", {elem}, &{err}); zz_unit(); }})"
        ))
    }

    /// Resolve a multi-segment `Path` callee into a method-dispatch pair
    /// `(impl_method_full_name, receiver_expr)`. Returns `None` when the
    /// path is not a recognized struct-method call (e.g. it's a static
    /// helper like `mod.helper()` — those still go through the regular
    /// `reachable_funcs` path).
    ///
    /// Algorithm:
    ///   1. Walk the path from the end to find the longest prefix that
    ///      names a registered local variable. This handles cases like
    ///      `mod.rect.area()` where the local is `rect` (registered
    ///      under the bare name, not the module-prefixed form).
    ///   2. Once the local is found, look up its C type in `NameCtx`. If
    ///      the type is a struct, build the impl-method name
    ///      `<StructType>.<tail_method>` and look it up in
    ///      `reachable_funcs`.
    ///   3. As a fallback, if no local is found but the second-to-last
    ///      path segment matches a struct type name (e.g. `mod.Rectangle
    ///      .area()`), try `<StructType>.<method>`. This is uncommon
    ///      but lets the static-form `Rectangle.area(...)` work in
    ///      fixtures where the type name is used directly.
    pub(crate) fn resolve_path_receiver(
        &self,
        parts: &[String],
        names: &NameCtx,
    ) -> Option<(String, Expr)> {
        if parts.len() < 2 {
            return None;
        }
        let method = parts.last().cloned()?;

        // Strategy 1: longest-prefix local match.
        // parts = ["mod", "rect", "area"] → try "mod.rect" (no), then
        // "rect" (yes, since locals are registered under the bare name
        // and not the module-prefixed form). A plain `local.method()`
        // has the whole path as its receiver, so the prefix range must
        // reach `parts.len() - 1` — otherwise the two-part form (the most
        // common dot call) never reaches this strategy at all. The matched
        // lookup key is either the joined prefix or the last segment of
        // the prefix — whichever hits a registered local.
        for split in (1..parts.len()).rev() {
            let recv_parts = &parts[..split];
            let recv_joined = recv_parts.join(".");
            let Some(recv_tail) = recv_parts.last().cloned() else {
                continue;
            };
            let (matched_key, matched_tail) = if names.lookup(&recv_joined).is_some() {
                (recv_joined, recv_tail)
            } else if names.lookup(&recv_tail).is_some() {
                (recv_tail.clone(), recv_tail)
            } else {
                continue;
            };
            // A receiver with no registered C type (abstract/erased) is
            // not a dead end: shorter prefixes may still match.
            let Some(recv_type) = names.lookup_type(&matched_key) else {
                continue;
            };
            let unmangled = self
                .struct_name_from_c_type(recv_type)
                .and_then(|mangled| {
                    self.tp
                        .structs
                        .keys()
                        .find(|k| mangle(k) == *mangled)
                        .cloned()
                })
                .or_else(|| {
                    // Boxed receiver: resolve through the checker type.
                    let span = zz_frontend::span::Span::new(0, 0);
                    self.checker_struct_of(names, &matched_tail, Some(span))
                });
            if let Some(unmangled) = unmangled {
                if let Some((impl_name, path)) = self.struct_method_target(&unmangled, &method) {
                    let span = zz_frontend::span::Span::new(0, 0);
                    let recv_expr = if path.is_empty() {
                        Expr::Ident {
                            name: matched_tail,
                            span,
                            node_id: zz_frontend::ast::NodeId::default(),
                        }
                    } else {
                        let mut rparts = vec![matched_tail];
                        rparts.extend(path);
                        Expr::Path {
                            parts: rparts,
                            span,
                            node_id: zz_frontend::ast::NodeId::default(),
                        }
                    };
                    return Some((impl_name, recv_expr));
                }
            }
            // Enum-typed local (`zz_value` erasure): resolve `Enum.method`
            // the same way. No promotion: variants carry no embedded values.
            if let Some(ename) = self.checker_enum_of(names, &matched_tail, None) {
                if let Some(impl_name) = self.enum_method_target(&ename, &method) {
                    let span = zz_frontend::span::Span::new(0, 0);
                    let recv_expr = Expr::Ident {
                        name: matched_tail,
                        span,
                        node_id: zz_frontend::ast::NodeId::default(),
                    };
                    return Some((impl_name, recv_expr));
                }
            }
        }

        // Strategy 1.5: field-path receiver with a native-handle leaf
        // type (#423). parts = ["b", "slot", "get"]: `b` is a local
        // struct but `get` is no `Box` method — it is `cell.get` on the
        // field. Walk struct fields from the head's checker type; when
        // the leaf maps to a native namespace with a reachable/supported
        // `{ns}.{method}`, dispatch with the receiver path as first
        // argument. Longest receiver first, mirroring strategy 1.
        // Only exact leaf types: options/generics stay on the old paths.
        for split in (2..parts.len()).rev() {
            let recv_parts = &parts[..split];
            let head = &recv_parts[0];
            if names.lookup(head).is_none() {
                continue;
            }
            let mut cur = match names.checker_types.get(head) {
                Some(t) => t.clone(),
                None => continue,
            };
            let mut ok = true;
            for seg in &recv_parts[1..] {
                let sname = match &cur {
                    zz_checker::Type::Struct(s, _) => s.clone(),
                    _ => {
                        ok = false;
                        break;
                    }
                };
                let bare = sname.rsplit('.').next().unwrap_or(&sname).to_string();
                let field_ty = self
                    .tp
                    .structs
                    .get(&sname)
                    .or_else(|| self.tp.structs.get(&bare))
                    .and_then(|sig| sig.fields.iter().find(|(n, _)| n == seg))
                    .map(|(_, t)| t.clone());
                match field_ty {
                    Some(t) => cur = t,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            // Same type→namespace mapping as the 2-part local arm above.
            let ns: Option<String> = match &cur {
                zz_checker::Type::Str => Some("str".to_string()),
                zz_checker::Type::Array(_) => Some("vec".to_string()),
                zz_checker::Type::Dict(_, _) => Some("dict".to_string()),
                zz_checker::Type::Option(_) => Some("option".to_string()),
                zz_checker::Type::Result(_, _) => Some("result".to_string()),
                zz_checker::Type::Db => Some("sqlz".to_string()),
                zz_checker::Type::TcpStream | zz_checker::Type::TcpListener => {
                    Some("net".to_string())
                }
                zz_checker::Type::HttpServer
                | zz_checker::Type::Response
                | zz_checker::Type::HttpRequest => Some("http".to_string()),
                zz_checker::Type::Json => Some("json".to_string()),
                zz_checker::Type::Bytes => Some("bytes".to_string()),
                zz_checker::Type::Chan => Some("chan".to_string()),
                zz_checker::Type::Opaque(tag) => Some(tag.clone()),
                _ => None,
            };
            let Some(ns) = ns else { continue };
            let candidate = format!("{ns}.{method}");
            let std_candidate = format!("std.{ns}.{method}");
            // Reachable-first, but only for spellings this backend can
            // really call: the callgraph records `<recv-ns>.<method>`
            // candidates for every receiver type, so a ghost (`str.len`
            // on a `str` field) would otherwise abort here instead of
            // falling through to the bare native below (#521).
            if self.ns_method_usable(&ns, &method)
                && (self.reachable_natives.contains(&candidate)
                    || self.reachable_natives.contains(&std_candidate)
                    || native_supported(&candidate))
            {
                let span = zz_frontend::span::Span::new(0, 0);
                return Some((
                    candidate,
                    Expr::Path {
                        parts: recv_parts.to_vec(),
                        span,
                        node_id: zz_frontend::ast::NodeId::default(),
                    },
                ));
            }
        }

        // Strategy 2: type-name-as-receiver (static form).
        // parts = ["mod", "Rectangle", "area"] → try "mod.Rectangle.area"
        // and "Rectangle.area" against `reachable_funcs` directly. This
        // is uncommon but lets the static-form `Rectangle.area(...)`
        // work in fixtures where the type name is used directly.
        for split in 1..parts.len() - 1 {
            let recv_joined = parts[..split].join(".");
            let impl_name = format!("{recv_joined}.{method}");
            if self.reachable_funcs.contains(&impl_name) {
                let span = zz_frontend::span::Span::new(0, 0);
                let recv_expr = Expr::Ident {
                    name: "self".to_string(),
                    span,
                    node_id: zz_frontend::ast::NodeId::default(),
                };
                return Some((impl_name, recv_expr));
            }
        }

        None
    }

    /// Best-effort static ZZ type of an expression when the HIR span-type
    /// table has no entry.
    ///
    /// Top-level (`<top>`) span types are dropped when typed programs merge
    /// (their spans restart per file and would collide), so a method call
    /// whose receiver is not a local binding has no recorded type:
    /// `maybe_ok().unwrap()`, `[3, 1, 2].reverse()`, `json.parse(s).expect(..)`,
    /// `Point{..}.area()`. Those receivers still have a syntactically certain
    /// type, which is what method dispatch needs to pick its namespace.
    ///
    /// Only certain shapes are handled — a wrong answer would miscompile, so
    /// anything ambiguous returns `None` and the caller keeps its
    /// free-function fallback (never a guess).
    pub(crate) fn infer_expr_type(&self, e: &Expr, names: &NameCtx) -> Option<zz_checker::Type> {
        match e {
            Expr::Ident { name, .. } => names.checker_types.get(name).cloned(),
            Expr::Path { parts, .. } => names.checker_types.get(&parts.join(".")).cloned(),
            Expr::Paren { expr, .. } => self.infer_expr_type(expr, names),
            Expr::Str { .. } | Expr::Fmt { .. } => Some(zz_checker::Type::Str),
            Expr::Int { .. } => Some(zz_checker::Type::Int),
            Expr::Float { .. } => Some(zz_checker::Type::Float),
            Expr::Bool { .. } => Some(zz_checker::Type::Bool),
            // Element types only feed display/`Enum`/`Struct` dispatch, never
            // the namespace choice, so an unknown element is `unit`.
            Expr::Array { elems, .. } => {
                let elem = elems
                    .first()
                    .and_then(|e| self.infer_expr_type(e, names))
                    .unwrap_or(zz_checker::Type::Unit);
                Some(zz_checker::Type::Array(Box::new(elem)))
            }
            Expr::Dict { entries, .. } => {
                let val = entries
                    .first()
                    .and_then(|(_, v)| self.infer_expr_type(v, names))
                    .unwrap_or(zz_checker::Type::Unit);
                Some(zz_checker::Type::Dict(
                    Box::new(zz_checker::Type::Unit),
                    Box::new(val),
                ))
            }
            Expr::StructInit { name, .. } => {
                Some(zz_checker::Type::Struct(name.clone(), Vec::new()))
            }
            Expr::Index { obj, .. } => match self.infer_expr_type(obj, names)? {
                zz_checker::Type::Array(elem) => Some(*elem),
                zz_checker::Type::Dict(_, val) => Some(*val),
                zz_checker::Type::Bytes => Some(zz_checker::Type::Int),
                zz_checker::Type::Str => Some(zz_checker::Type::Str),
                _ => None,
            },
            Expr::Call { callee, .. } => {
                // `x.expect(msg)`, `x.unwrap()`, `x.unwrap_or(def)`: resolve
                // the method namespace from the receiver's Result/Option type
                // (so `regexp.compile("...").expect(...)` picks `result.*`),
                // not from the unwrapped return type.
                if let Expr::Field {
                    obj, name: method, ..
                } = callee.as_ref()
                {
                    if matches!(method.as_str(), "expect" | "unwrap" | "unwrap_or") {
                        return self.infer_expr_type(obj, names);
                    }
                }
                // Call results take the callee's declared return type. The
                // loader qualifies same-file calls with their module
                // (`unwrap_test.maybe_ok`), so try the joined spelling, the
                // leaf, and each `std.`-canonical twin.
                let name = match callee.as_ref() {
                    Expr::Ident { name, .. } => name.clone(),
                    Expr::Path { parts, .. } => parts.join("."),
                    _ => return None,
                };
                let leaf = name.rsplit('.').next().unwrap_or(&name);
                // Pure-ZZ stdlib functions are seeded under their fully
                // qualified spelling (`std.regexp.compile`), so try that
                // too (the bare `regexp.compile` spelling is not seeded).
                let cands = [
                    name.clone(),
                    format!("std.{name}"),
                    leaf.to_string(),
                    format!("std.{leaf}"),
                ];
                cands
                    .iter()
                    .find_map(|c| self.tp.funcs.get(c).map(|sig| sig.ret.clone()))
            }
            _ => None,
        }
    }

    /// Append one array/tuple element, boxing it into a `zz_value` first.
    /// Unboxed structs (raw C values: literals, locals, field reads) route
    /// through `emit_boxed_value` instead of emitting; raw scalars box via
    /// the operand helper; already-boxed expressions pass through unchanged.
    /// Without this, `(int, UnboxedStruct)` tuples and `[Point{...}]`
    /// arrays hand a raw C struct to `zz_vec_append(zz_value)` and the C
    /// build fails.
    ///
    /// The boxed object is freshly constructed per element, and
    /// `zz_vec_append` clones for store — so the temp is released right
    /// after the append statement. Without the release, every iteration
    /// of a loop building such tuples retains one object (~0.5KB/draw
    /// for a 4-int struct). The release only fires for temp names
    /// `emit_boxed_value` created (inline fallbacks like `zz_unit()` are
    /// appended bare, and borrowed locals never reach this branch).
    pub(crate) fn append_container_item(
        &self,
        arr_var: &str,
        item: &Expr,
        names: &mut NameCtx,
        out: &mut String,
    ) {
        let unboxed: Option<String> = match self.ty_at(names, item.span()) {
            Some(zz_checker::Type::Struct(s, _)) if self.is_unboxed_struct(s) => Some(s.clone()),
            // An inline `StructInit` (e.g. `[R{v: 1}]`) has no HIR span entry for
            // `ty_at` to consult, so fall back to matching the literal name
            // directly — mirroring `unboxed_struct_of_expr` (context.rs).
            _ => match item {
                Expr::StructInit { name: s, .. } if self.is_unboxed_struct(s) => Some(s.clone()),
                _ => None,
            },
        };
        if let Some(sname) = unboxed {
            let tmp = self.emit_boxed_value(&sname, item, names, out);
            if is_simple_ident(&tmp) {
                out.push_str(&format!(
                    "    {{ int _e = 0; zz_vec_append({arr_var}, {tmp}, &_e); zz_release(&{tmp}); }}\n"
                ));
            } else {
                out.push_str(&format!(
                    "    {{ int _e = 0; zz_vec_append({arr_var}, {tmp}, &_e); }}\n"
                ));
            }
            return;
        }
        // Flat variable-mode enum elements need boxing to zz_value before
        // append, since `zz_vec_append` expects zz_value arguments.
        if let Some(ename) = self.enum_arg_type(item, names) {
            let item_emit = self.emit_expr(item, names, out);
            let item_val = self.box_enum_value(&item_emit, &ename, names, out);
            out.push_str(&format!(
                "    {{ int _e = 0; zz_vec_append({arr_var}, {item_val}, &_e); }}\n"
            ));
            out.push_str(&format!("    zz_release(&{item_val});\n"));
            return;
        }
        // `zz_vec_append` retains the element, so an f-string builder stays
        // bare (its own cleanup releases the builder share).
        self.fmt_borrow.set(true);
        let item_val = self.emit_expr(item, names, out);
        // Auto-box if needed (historical Ident fast path, preserved).
        // For a refcounted Ident, `emit_expr` already produced `zz_clone(cid)`
        // — an owned temp that `zz_vec_append` clones into the array. We must
        // release that temp after the append, or the share leaks (one boxed
        // object per array element). Scalar Ident / inline fallbacks need no
        // release (no heap share created).
        let (boxed, boxed_is_owned_temp) = if let Expr::Ident { name: n, .. } = item {
            let b = auto_box(&item_val, names.lookup_type(n));
            let is_owned = b.starts_with("zz_clone(");
            (b, is_owned)
        } else {
            (box_scalar_operand(item, names, &item_val), false)
        };
        if boxed_is_owned_temp {
            let tmp = names.fresh("_arr_el");
            out.push_str(&format!("    zz_value {tmp} = {boxed};\n"));
            out.push_str(&format!(
                "    {{ int _e = 0; zz_vec_append({arr_var}, {tmp}, &_e); }}\n"
            ));
            out.push_str(&format!("    zz_release(&{tmp});\n"));
        } else {
            out.push_str(&format!(
                "    {{ int _e = 0; zz_vec_append({arr_var}, {boxed}, &_e); }}\n"
            ));
        }
    }
    pub(crate) fn box_index_arg(&self, e: &Expr, emitted: String, names: &NameCtx) -> String {
        if let Expr::Ident { name, .. } = e {
            return auto_box(&emitted, names.lookup_type(name));
        }
        if let Expr::Path { parts, .. } = e {
            let joined = parts.join(".");
            if let Some(ty) = names.lookup_type(&joined) {
                return auto_box(&emitted, Some(ty));
            }
        }
        if emitted.starts_with("(int64_t)(") || emitted.starts_with("(int64_t)") {
            return format!("zz_int({emitted})");
        }
        if emitted.starts_with("(double)(") {
            return format!("zz_float({emitted})");
        }
        if emitted.starts_with("(bool)(") {
            return format!("zz_bool({emitted})");
        }
        emitted
    }

    /// Box a raw-scalar index-store RHS to a `zz_value` before storing.
    /// Extracted from the `obj[idx] = v` lowering so compound assignment
    /// (`obj[idx] OP= v`) boxes identically.
    ///
    /// Returns `(expression, needs_release)`. `needs_release` is `true` when
    /// the expression is a named variable owning a `zz_value` share that the
    /// caller must release after the store consumes it (only struct RHS, via
    /// `box_raw_struct`). Scalar/immediate results (`zz_int(…)` etc.) return
    /// `false` — they are either immediates or already-owned `zz_value`s that
    /// the consuming runtime function (`zz_index_set`, `zz_object_set_field`)
    /// takes ownership of.
    pub(crate) fn box_index_store_value(
        &self,
        value: &Expr,
        val: String,
        names: &mut NameCtx,
        out: &mut String,
    ) -> (String, bool) {
        let ast_says_scalar = super::expr_emits_raw_scalar(value, names);
        let ident = match value {
            Expr::Ident { name, .. } => Some(name.as_str()),
            _ => None,
        };
        let val_is_actually_scalar = crate::context::emitted_is_raw_scalar(&val, names, ident)
            || (ast_says_scalar && !val.starts_with("zz_"));
        let value_is_scalar = ast_says_scalar || val_is_actually_scalar;
        if value_is_scalar {
            if let Expr::Ident { name, .. } = value {
                let name_str = name.clone();
                (auto_box(&val, names.lookup_type(&name_str)), false)
            } else if let Expr::Path { parts, .. } = value {
                let joined = parts.join(".");
                (auto_box(&val, names.lookup_type(&joined)), false)
            } else if val.starts_with("(double)(") {
                (format!("zz_float({val})"), false)
            } else if val.starts_with("(bool)(") {
                (format!("zz_bool({val})"), false)
            } else if val_is_actually_scalar {
                // Genuinely raw scalar (int ident/arithmetic):
                // box it. (String concats over string idents
                // trip the AST-only check above but lower to
                // a zz_value — wrapping one in zz_int is a C
                // type error.)
                (format!("zz_int({val})"), false)
            } else {
                (val, false)
            }
        } else if let Some(sname) = self.struct_box_name(value, names) {
            // Struct RHS must be boxed to a zz_value before zz_index_set /
            // zz_object_set_field consume it as `item: zz_value`. Emits the
            // field-copy statements to `out` and returns the boxed object.
            // `box_raw_struct` creates a named `__eqobjN` variable owning a
            // share; the caller must release it unless the consumer
            // (`zz_index_set`) does so.
            (self.box_raw_struct(&sname, &val, names, out), true)
        } else {
            (val, false)
        }
    }

    /// Raw C scalar to store into a flat scalar array element (`int64_t` /
    /// `double` / `bool`). Literals keep their natural text; boxed scalars
    /// (`zz_int(…)`, `zz_float(…)`, `zz_bool(…)`) are unwrapped, and any
    /// other boxed `zz_value` is projected through its scalar field so a
    /// `zz_value` never lands in a raw `T *` slot.
    pub(crate) fn flat_store_raw_value(
        &self,
        value: &Expr,
        val: &str,
        boxed_val: &str,
        elem: &str,
    ) -> String {
        match value {
            Expr::Bool { value, .. } => {
                return if *value { "true" } else { "false" }.to_string();
            }
            Expr::Int { value, .. } => return value.to_string(),
            Expr::Float { value, .. } => return value.to_string(),
            _ => {}
        }
        for prefix in ["zz_int(", "zz_float(", "zz_bool("] {
            if let Some(inner) = boxed_val
                .strip_prefix(prefix)
                .and_then(|s| s.strip_suffix(')'))
            {
                return inner.to_string();
            }
        }
        if !val.starts_with("zz_") {
            return val.to_string();
        }
        let field = match elem {
            "double" => "f",
            "bool" => "b",
            _ => "i",
        };
        format!("({boxed_val}).{field}")
    }

    /// Record that `arr`'s length equals `limit_expr` for bounds-check
    /// elimination. Called when a while condition is `i < len(arr)`:
    /// inside the loop, `arr[i]` is provably in bounds because `i < len(arr)`.
    fn record_array_len_for_loop_bound(right: &Expr, names: &mut NameCtx, limit_expr: &str) {
        if let Expr::Call { callee, args, .. } = right {
            if let Expr::Ident {
                name: callee_name, ..
            } = callee.as_ref()
            {
                if callee_name == "len" && args.len() == 1 {
                    if let Expr::Ident { name: arr_name, .. } = &args[0] {
                        names
                            .array_len_exprs
                            .insert(arr_name.clone(), limit_expr.to_string());
                    }
                }
            }
        }
    }

    /// Emit a C expression for a string literal. For SSO-sized literals
    /// classified non-escaping, emits a stack-resident zz_str header
    /// (released in O(1) at frame exit) instead of `zz_str_static` /
    /// `zz_str_new`. Emits any needed declaration into `out` and returns
    /// the `zz_value` expression referencing it.
    pub(crate) fn emit_str_literal(
        &self,
        s: &str,
        span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        // Stack-resident zz_str header for non-escaping SSO literals:
        // header + inline data both live on the C stack, released when the
        // frame exits. Only safe for SSO-sized strings (<= 23 bytes,
        // matching ZZ_SSO_MAX) with no NUL (heap data would leak on stack
        // exit).
        let is_sso = s.len() <= 23 && !s.contains('\0');
        // Stack-resident zz_str header for non-escaping SSO literals: header
        // + inline data both live on the C stack, released when the frame
        // exits. Only safe when the zz_value cannot outlive the stack frame
        // — i.e. loop arenas (reset per iteration). `_static_arena` and
        // `_func_arena` strings must not use stack promotion because the
        // zz_value may be stored in a global (`zz_global_*`) that outlives
        // the init/function frame, leaving a dangling pointer (#421 analog
        // for string literals assigned to module globals).
        if is_sso {
            if let Some(arena) = self.arena_for(span) {
                if arena.starts_with("_loop_") {
                    let s_var = names.fresh("_sstr");
                    let v_var = names.fresh("_sv");
                    let escaped = Self::c_escape(s);
                    let len = s.len();
                    out.push_str(&format!(
                        "    zz_str {s_var} = {{ ZZ_STR_STACK_MAGIC, 0, 0, 0, {len}, ZZ_STR_CHARLEN_UNKNOWN, 0, 0, 0, {{.sso = \"{escaped}\"}} }};\n    zz_value {v_var} = {{ZZ_STR, {{.s = &{s_var}}}}};\n"
                    ));
                    out.push_str("    ZZ_STAT_INC(stack_promotions);\n");
                    return v_var;
                }
            }
        }
        Self::emit_str_literal_plain(s)
    }

    /// Plain string-literal emission without stack promotion: `zz_str_static`
    /// for normal literals, `zz_str_new` for NUL-containing ones. Used by
    /// call sites that don't have span/names/out available (pattern
    /// literals, format-string text parts).
    pub(crate) fn emit_str_literal_plain(s: &str) -> String {
        if s.contains('\0') {
            let mut o = String::from("\"");
            for c in s.chars() {
                match c {
                    '"' => o.push_str("\\\""),
                    '\\' => o.push_str("\\\\"),
                    '\n' => o.push_str("\\n"),
                    '\r' => o.push_str("\\r"),
                    '\t' => o.push_str("\\t"),
                    c if (c as u32) < 32 => o.push_str(&format!("\\{:03o}", c as u32)),
                    c => o.push(c),
                }
            }
            o.push('"');
            return format!("zz_str_new({o}, {})", s.len());
        }
        let mut o = String::from("\"");
        let mut it = s.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                '\n' => o.push_str("\\n"),
                '\r' => o.push_str("\\r"),
                '\t' => o.push_str("\\t"),
                c if (c as u32) < 32 => {
                    o.push_str(&format!("\\x{:02x}", c as u32));
                    if matches!(it.peek(), Some(n) if n.is_ascii_hexdigit()) {
                        o.push_str("\" \"");
                    }
                }
                c => o.push(c),
            }
        }
        o.push('"');
        format!("zz_str_static({o})")
    }

    /// Escape a raw string for embedding as a C string literal body
    /// (without the `zz_str_static` wrapper).
    fn c_escape(s: &str) -> String {
        let mut o = String::new();
        let mut it = s.chars().peekable();
        while let Some(c) = it.next() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                '\n' => o.push_str("\\n"),
                '\r' => o.push_str("\\r"),
                '\t' => o.push_str("\\t"),
                c if (c as u32) < 32 => {
                    // Same greedy-`\x` split as emit_str_literal above.
                    o.push_str(&format!("\\x{:02x}", c as u32));
                    if matches!(it.peek(), Some(n) if n.is_ascii_hexdigit()) {
                        o.push_str("\" \"");
                    }
                }
                c => o.push(c),
            }
        }
        o
    }

    /// Lower `sqlz.query(sql)` / `sqlz.exec(sql)` (+ `db.*` alias) to
    /// zero-alloc C FFI: static template with `{expr}` → `?N`, bound exprs
    /// collected into a binds array, then the native-convention
    /// `zz_db_query` / `zz_db_exec` (db, sql_str, binds_array) which call
    /// `sqlite3_prepare_v2` + `sqlite3_bind_*` + `sqlite3_step`.
    /// The receiver arrives separately (`method_receiver`); `sql_args`
    /// holds the user args ([sql]).
    fn emit_db_call(
        &self,
        cname: &str,
        method_receiver: Option<&Expr>,
        sql_args: Vec<&Expr>,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        // Free-form static calls carry the handle first (`sqlz.query(db,
        // sql)`, `pg.exec(db, sql)`); method form carries it as the
        // receiver. A single bare SQL arg keeps the old unit-receiver
        // shape (invalid at runtime — the handle tags mismatch — exactly
        // like the VM's expect_db error, minus the message).
        let (recv_expr, sql_args): (Option<Expr>, Vec<&Expr>) = match method_receiver {
            Some(_) => (None, sql_args),
            None if sql_args.len() >= 2 => {
                let mut it = sql_args.into_iter();
                let db = it.next().map(|e| (*e).clone());
                (db, it.collect())
            }
            None => (None, sql_args),
        };
        // The DB natives only borrow the handle for the duration of the
        // call. Give the receiver an owned temporary (locals arrive as a
        // clone, calls as an owned result) and release it after the call,
        // so neither a helper return nor a local's +1 leaks the backend.
        let recv_c = match (method_receiver, recv_expr.as_ref()) {
            (Some(r), _) => {
                let raw = self.emit_expr(r, names, out);
                match r {
                    Expr::Ident { name, .. } => auto_box(&raw, names.lookup_type(name)),
                    _ => raw,
                }
            }
            (None, Some(db)) => {
                let raw = self.emit_expr(db, names, out);
                match db {
                    Expr::Ident { name, .. } => auto_box(&raw, names.lookup_type(name)),
                    _ => raw,
                }
            }
            (None, None) => "zz_unit()".to_string(),
        };
        // Split SQL into template + bound exprs.
        let (template, bound): (String, Vec<Expr>) = match sql_args.first() {
            Some(Expr::Fmt { parts, .. }) => {
                let mut t = String::new();
                let mut b = Vec::new();
                let mut n = 0u32;
                for p in parts.iter() {
                    match p {
                        FmtPart::Text(s) => t.push_str(s),
                        FmtPart::Expr(e, _) => {
                            n += 1;
                            t.push_str(&format!("?{n}"));
                            b.push((**e).clone());
                        }
                    }
                }
                (t, b)
            }
            Some(Expr::Paren { expr, .. }) => match expr.as_ref() {
                Expr::Fmt { parts, .. } => {
                    let mut t = String::new();
                    let mut b = Vec::new();
                    let mut n = 0u32;
                    for p in parts.iter() {
                        match p {
                            FmtPart::Text(s) => t.push_str(s),
                            FmtPart::Expr(e, _) => {
                                n += 1;
                                t.push_str(&format!("?{n}"));
                                b.push((**e).clone());
                            }
                        }
                    }
                    (t, b)
                }
                other => (self.sql_text_of(other), Vec::new()),
            },
            Some(other) => (self.sql_text_of(other), Vec::new()),
            None => (String::new(), Vec::new()),
        };
        let n = bound.len();
        // Static template as a zz_value string (avoids raw char* in the
        // native call convention) + binds collected into a zz array.
        let tvar = names.fresh("zz_sql");
        out.push_str(&format!(
            "    zz_value {tvar} = zz_str_static(\"{}\");\n",
            Self::c_escape(&template)
        ));
        // Emit bound values as zz_value temporaries.
        let mut bvars: Vec<String> = Vec::with_capacity(n);
        for (i, b) in bound.iter().enumerate() {
            let raw = self.emit_expr(b, names, out);
            let boxed = match b {
                Expr::Ident { name, .. } => auto_box(&raw, names.lookup_type(name)),
                Expr::Path { parts, .. } => {
                    let joined = parts.join(".");
                    auto_box(&raw, names.lookup_type(&joined))
                }
                _ => box_scalar_operand(b, names, &raw),
            };
            let bv = names.fresh("zz_bind");
            out.push_str(&format!("    zz_value {bv} = {boxed};\n"));
            let _ = i;
            bvars.push(bv);
        }
        let arr = names.fresh("zz_binds");
        if n == 0 {
            out.push_str(&format!("    zz_value {arr} = zz_array_new();\n"));
        } else {
            // Build the binds array with the move-aware push: `arr` is
            // reassigned, so it grows in place instead of duplicating on
            // every element.
            out.push_str(&format!("    zz_value {arr} = zz_array_new();\n"));
            for bv in &bvars {
                out.push_str(&format!(
                    "    {{ int _e = 0; {arr} = zz_vec_push_take({arr}, {bv}, &_e); }}\n"
                ));
            }
        }
        let is_query = matches!(
            cname,
            "sqlz.query" | "std.sqlz.query" | "pg.query" | "std.sqlz.postgres.query"
        );
        let rt = if is_query {
            "zz_db_query"
        } else {
            "zz_db_exec"
        };
        // Native convention (db, sql_str, binds_array) → route through
        // zz_call_native3 so err plumbing matches every other native.
        // The statement expression scopes the borrowed receiver so the
        // release runs immediately after the call, not at block exit.
        let db_tmp = names.fresh("zz_db_arg");
        let ret_tmp = names.fresh("zz_db_ret");
        format!(
            "({{ zz_value {db_tmp} = {recv_c}; \
             zz_value {ret_tmp} = zz_call_native3({rt}, {db_tmp}, {tvar}, {arr}); \
             zz_release(&{db_tmp}); \
             {ret_tmp}; }})"
        )
    }

    /// Best-effort static text of a non-Fmt SQL arg (plain string literal
    /// or anything else — the latter lowers to "" and the runtime reports
    /// the SQLite error verbatim).
    fn sql_text_of(&self, e: &Expr) -> String {
        match e {
            Expr::Str { value, .. } => value.clone(),
            _ => String::new(),
        }
    }

    /// Emit a `match scrutinee { ... }` as an if/else chain on the tag,
    /// binding the payload in each arm. Shared by `Expr::Match` and
    /// desugared `Expr::IfLet`.
    /// Recursively bind a pattern to a scrutinee value. Used for nested
    /// variant patterns like `.some(.some(v))` where each inner variant
    /// needs tag-checking and payload extraction.
    /// Returns the number of open if-blocks that must be closed AFTER the arm body.
    pub(crate) fn emit_pattern_bind(
        &self,
        pat: &Pattern,
        scrut: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> usize {
        match pat {
            Pattern::Binding { name, .. } => {
                // Record the checker's type for method dispatch:
                // destructured/match bindings otherwise lower untyped,
                // and multi-namespace methods (str/vec.contains)
                // misresolve through the generic fallback (#417).
                // Name-keyed (scope-free): use-site spans do not resolve
                // for these bindings, so only this record reaches the
                // 2-part method arm. Mirrors the Decl path.
                if let Some(ty) = self.ty_at(names, name.span) {
                    names.checker_types.insert(name.name.clone(), ty.clone());
                }
                // Green: arm bindings live in frame cells (a yield in
                // the arm body resumes past this declaration).
                if self.green_active() {
                    let (ptr, deref, n) = self.green_cell(names, "zz_value", true, out, None);
                    out.push_str(&format!("        {deref} = {scrut};\n"));
                    names.enter_cell(&name.name, &ptr, &deref, "zz_value", n);
                } else {
                    let cid = names.enter(&name.name);
                    out.push_str(&format!("        zz_value {cid} = {scrut};\n"));
                }
                0
            }
            Pattern::Variant { name, arg, .. } => {
                // User-enum variants (anything outside the builtins)
                // resolve to qualified object names via the HIR enum
                // table; ambiguous short names chain `||` over every
                // candidate (the checker already proved exactly one can
                // match a well-typed scrutinee).
                if !matches!(name.as_str(), "ok" | "err" | "some" | "none") {
                    let cands = self.enum_candidates(name);
                    if cands.is_empty() {
                        return 0;
                    }
                    let cond = cands
                        .iter()
                        .map(|q| format!("zz_enum_is(&{scrut}, \"{q}\")"))
                        .collect::<Vec<_>>()
                        .join(" || ");
                    out.push_str(&format!("        if ({cond}) {{\n"));
                    let inner_open = if let Some(inner) = arg {
                        match inner.as_ref() {
                            Pattern::Tuple { pats, .. } => {
                                // Multi-field pattern `.Op(k, p)`: extract
                                // value0, value1, ... and bind each element.
                                for (i, pat) in pats.iter().enumerate() {
                                    let field_name = if pats.len() == 1 {
                                        "value".to_string()
                                    } else {
                                        format!("value{i}")
                                    };
                                    let field_tmp = names.fresh("_field");
                                    out.push_str(&format!(
                                        "            zz_value {field_tmp} = zz_object_get_field(&{scrut}, \"{field_name}\");\n"
                                    ));
                                    self.emit_pattern_bind(pat, &field_tmp, names, out);
                                }
                                0
                            }
                            _ => {
                                // Single-field pattern `.Op(x)`: extract "value" field
                                // (backward compatible with single-payload variants).
                                let payload_tmp: String = if self.green_active() {
                                    let (_, deref, _) = self.green_cell(
                                        names,
                                        "zz_value",
                                        false,
                                        out,
                                        Some("_green_arena"),
                                    );
                                    out.push_str(&format!(
                                        "            {deref} = zz_object_get_field(&{scrut}, \"value\");\n"
                                    ));
                                    deref
                                } else {
                                    let payload_tmp = names.fresh("_payload");
                                    out.push_str(&format!(
                                        "            zz_value {payload_tmp} = zz_object_get_field(&{scrut}, \"value\");\n"
                                    ));
                                    payload_tmp
                                };
                                self.emit_pattern_bind(inner, &payload_tmp, names, out)
                            }
                        }
                    } else {
                        0
                    };
                    // Don't close this block yet — the arm body must be inside it.
                    return 1 + inner_open;
                }
                let tag_check = match name.as_str() {
                    "ok" => "ZZ_RESULT_OK",
                    "err" => "ZZ_RESULT_ERR",
                    "some" => "ZZ_OPTION_SOME",
                    "none" => "ZZ_OPTION_NONE",
                    _ => return 0,
                };
                let extractor = match name.as_str() {
                    "ok" => "zz_match_ok",
                    "err" => "zz_match_err",
                    "some" => "zz_match_some",
                    _ => return 0,
                };
                out.push_str(&format!("        if ({scrut}.tag == {tag_check}) {{\n"));
                let inner_open = if let Some(inner) = arg {
                    let payload_tmp: String = if self.green_active() {
                        let (_, deref, _) =
                            self.green_cell(names, "zz_value", false, out, Some("_green_arena"));
                        out.push_str(&format!("            {deref} = {extractor}({scrut});\n"));
                        deref
                    } else {
                        let payload_tmp = names.fresh("_payload");
                        out.push_str(&format!(
                            "            zz_value {payload_tmp} = {extractor}({scrut});\n"
                        ));
                        payload_tmp
                    };
                    self.emit_pattern_bind(inner, &payload_tmp, names, out)
                } else {
                    0
                };
                // Don't close this block yet — the arm body must be inside it.
                1 + inner_open
            }
            _ => 0,
        }
    }

    /// Qualified enum names (`Enum.Variant`) holding a variant `short`
    /// (`.Variant` patterns name it short). Sorted for deterministic
    /// codegen; usually exactly one candidate.
    fn enum_candidates(&self, short: &str) -> Vec<String> {
        let mut out: Vec<String> = self
            .tp
            .enums
            .iter()
            .filter(|(_, sig)| sig.variants.iter().any(|(v, _)| v == short))
            .map(|(ename, _)| format!("{ename}.{short}"))
            .collect();
        out.sort();
        out
    }

    /// Emit a guard-visible payload declaration and return
    /// `(name, cid, ctype)` for per-arm registration. The declaration
    /// text lands wherever the caller emits it (before the arm chain);
    /// registration happens per-arm via `bind_existing`. Returns `None`
    /// for non-`Binding` patterns and in green closures.
    fn emit_guard_hoist_decl(
        &self,
        extractor: &str,
        pat: &Pattern,
        scalar_ctype: Option<&str>,
        names: &mut NameCtx,
        out: &mut String,
    ) -> Option<(String, String, String)> {
        if self.green_active() {
            return None;
        }
        let Pattern::Binding { name, .. } = pat else {
            return None;
        };
        // The binding is always declared as `zz_value {cid}`, regardless of
        // the payload's scalar C type. Register the logical ZZ type in
        // checker_types so emit_guard_expr can unbox it (e.g. `({cid}).i`)
        // when the guard compares the payload against a scalar.
        let logical_ty = match scalar_ctype {
            Some("int64_t") => Some(zz_checker::Type::Int),
            Some("double") => Some(zz_checker::Type::Float),
            Some("bool") => Some(zz_checker::Type::Bool),
            _ => None,
        };
        if let Some(lt) = logical_ty {
            names.checker_types.insert(name.name.clone(), lt);
        }
        let payload_tmp = names.fresh("_payload");
        out.push_str(&format!("        zz_value {payload_tmp} = {extractor};\n"));
        let cid = names.fresh("v");
        // Declare `cid` with the registered ctype so `emit_guard_expr` /
        // `scalar_operand_c` can emit it as a raw C scalar when the ctype is
        // int64_t/double/bool. Always declaring `zz_value` here while
        // registering a scalar ctype made later guard-emission emit the
        // bare `zz_value` identifier (e.g. `v4 > 10`), which fails to
        // compile (struct vs int).
        let decl = match scalar_ctype {
            Some("int64_t") => format!("int64_t {cid} = {payload_tmp}.i;\n"),
            Some("double") => format!("double {cid} = {payload_tmp}.f;\n"),
            Some("bool") => format!("bool {cid} = {payload_tmp}.b;\n"),
            _ => format!("zz_value {cid} = {payload_tmp};\n"),
        };
        out.push_str(&decl);
        Some((
            name.name.clone(),
            cid,
            scalar_ctype
                .map(|c| c.to_string())
                .unwrap_or_else(|| "zz_value".to_string()),
        ))
    }

    /// Per-arm guard-hoist planning (see [`Self::emit_guard_hoist_decl`]):
    /// returns `(name, cid, ctype)` for guarded plain-`Binding` variant
    /// arms, emitting the declaration text immediately. The caller emits
    /// all of these BEFORE the arm chain and registers each one per-arm
    /// (via `bind_existing`) just before its guard, so every arm
    /// condition is in textual scope while lookup resolves the right
    /// arm's binding.
    fn guard_hoist_for_arm(
        &self,
        arm: &MatchArm,
        scrutinee: &Expr,
        scrut_tmp: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> Option<(String, String, String)> {
        arm.guard.as_ref()?;
        let arg_pat = match &arm.pat {
            Pattern::Variant { arg: Some(a), .. } => a.as_ref(),
            _ => return None,
        };
        let Pattern::Variant { name, .. } = &arm.pat else {
            return None;
        };
        // Enum variant: payload type from the scrutinee's enum.
        if !matches!(name.as_str(), "ok" | "err" | "some" | "none") {
            if self.enum_candidates(name).is_empty() {
                return None;
            }
            // Detect flat variable-mode enum scrutinee so we read the
            // payload from the struct field instead of zz_object_get_field.
            // Only treat as flat when the value is flat at runtime: a flat
            // local (`lookup_type` is `zz_enum_*`) or a direct construction
            // expression. Parameters and call results of variable-enum type
            // are boxed `zz_value` at the boundary.
            let flat_enum = self.ty_at(names, scrutinee.span()).and_then(|t| match t {
                zz_checker::Type::Enum(ename, _) if self.is_variable_enum(ename) => {
                    match scrutinee {
                        Expr::Ident {
                            name: ident_name, ..
                        } => names
                            .lookup_type(ident_name)
                            .map(|c| c.starts_with("zz_enum_"))
                            .unwrap_or(false)
                            .then_some(ename.clone()),
                        Expr::Call { callee, .. } => {
                            if let Expr::Path { parts, .. } = callee.as_ref() {
                                if parts.len() >= 2 {
                                    let head = parts[..parts.len() - 1].join(".");
                                    let variant = parts.last().cloned().unwrap_or_default();
                                    let ename_key =
                                        self.tp.enums.keys().find(|k| {
                                            k.split('.').next_back() == Some(head.as_str())
                                        });
                                    if let Some(ename_key) = ename_key {
                                        let sig = self.tp.enums.get(ename_key).unwrap();
                                        if sig.variable
                                            && sig.variants.iter().any(|(v, _)| *v == variant)
                                        {
                                            return Some(ename_key.clone());
                                        }
                                    }
                                }
                            }
                            None
                        }
                        _ => None,
                    }
                }
                _ => None,
            });
            let scalar = self.ty_at(names, scrutinee.span()).and_then(|t| match t {
                zz_checker::Type::Enum(ename, eargs) => self
                    .tp
                    .enums
                    .get(ename)
                    .and_then(|sig| sig.variants.iter().find(|(v, _)| v == name))
                    .and_then(|(_, p)| p.as_ref())
                    .map(|pty| {
                        // Substitute the scrutinee's arguments so generic
                        // payloads (`V(T)` under `Box<int>`) unbox.
                        let generics = self
                            .tp
                            .enums
                            .get(ename)
                            .map(|sig| sig.generics.clone())
                            .unwrap_or_default();
                        if generics.len() == eargs.len() {
                            let map: std::collections::HashMap<String, zz_checker::Type> =
                                generics.into_iter().zip(eargs.iter().cloned()).collect();
                            zz_checker::subst_type(pty, &map)
                        } else {
                            pty.clone()
                        }
                    })
                    .and_then(|t| match t {
                        zz_checker::Type::Int => Some("int64_t"),
                        zz_checker::Type::Float => Some("double"),
                        zz_checker::Type::Bool => Some("bool"),
                        _ => None,
                    }),
                _ => None,
            });
            // Tuple-pattern guards for flat enums (e.g. .Square(w, h) if ...).
            // `emit_guard_hoist_decl` only handles single Binding patterns;
            // tuple payloads need per-element hoisting from the struct field.
            if flat_enum.is_some() && matches!(arg_pat, Pattern::Tuple { .. }) {
                let ename = flat_enum.clone().unwrap();
                let member = format!("{}_v", name.as_str());
                let payload_types = self.variant_payload_type(&ename, name.as_str());
                if let Some(zz_checker::Type::Tuple(ts)) = payload_types {
                    if let Pattern::Tuple { pats, .. } = arg_pat {
                        for (i, pat) in pats.iter().enumerate() {
                            if let Pattern::Binding {
                                name: elem_name, ..
                            } = pat
                            {
                                let field_expr = format!("({scrut_tmp}).payload.{member}.f{i}");
                                let pty = ts.get(i).cloned().unwrap_or(zz_checker::Type::Int);
                                let boxed = match pty {
                                    zz_checker::Type::Int => format!("zz_int({field_expr})"),
                                    zz_checker::Type::Float => {
                                        format!("zz_float({field_expr})")
                                    }
                                    zz_checker::Type::Bool => {
                                        format!("zz_bool({field_expr})")
                                    }
                                    _ => field_expr,
                                };
                                let cid = names.fresh("v");
                                out.push_str(&format!("        zz_value {cid} = {boxed};\n"));
                                names.bind_existing(&elem_name.name, cid, "zz_value");
                                // Register the logical ZZ type so emit_guard_expr can
                                // unbox `zz_value` storage (e.g. `({cid}).i`) when
                                // the guard compares the payload against a scalar.
                                let logical_ty = match pty {
                                    zz_checker::Type::Int => Some(zz_checker::Type::Int),
                                    zz_checker::Type::Float => Some(zz_checker::Type::Float),
                                    zz_checker::Type::Bool => Some(zz_checker::Type::Bool),
                                    _ => None,
                                };
                                if let Some(lt) = logical_ty {
                                    names.checker_types.insert(elem_name.name.clone(), lt);
                                }
                            }
                        }
                    }
                    return None;
                }
            }
            let extractor = if flat_enum.is_some() {
                // Flat variable-mode enum: extract payload from struct field.
                let member = format!("{}_v", name.as_str());
                let field_expr = format!("({scrut_tmp}).payload.{member}");
                match scalar {
                    Some("int64_t") => format!("zz_int({field_expr})"),
                    Some("double") => format!("zz_float({field_expr})"),
                    Some("bool") => format!("zz_bool({field_expr})"),
                    // Struct/enum payloads are already `zz_value` (or a raw
                    // struct), usable directly as the extractor.
                    _ => field_expr,
                }
            } else {
                format!("zz_object_get_field(&{scrut_tmp}, \"value\")")
            };
            return self.emit_guard_hoist_decl(&extractor, arg_pat, scalar, names, out);
        }
        // Builtin variant: payload type from the scrutinee's Option/Result.
        let (variant, extractor) = match name.as_str() {
            "ok" => ("ok", format!("zz_match_ok({scrut_tmp})")),
            "err" => ("err", format!("zz_match_err({scrut_tmp})")),
            "some" => ("some", format!("zz_match_some({scrut_tmp})")),
            _ => return None,
        };
        let scalar = self
            .ty_at(names, scrutinee.span())
            .and_then(|t| match (t, variant) {
                (zz_checker::Type::Option(inner), "some") => Some(inner.as_ref()),
                (zz_checker::Type::Result(ok, _), "ok") => Some(ok.as_ref()),
                (zz_checker::Type::Result(_, err), "err") => Some(err.as_ref()),
                _ => None,
            })
            .and_then(|t| match t {
                zz_checker::Type::Int => Some("int64_t"),
                zz_checker::Type::Float => Some("double"),
                zz_checker::Type::Bool => Some("bool"),
                _ => None,
            });
        self.emit_guard_hoist_decl(&extractor, arg_pat, scalar, names, out)
    }

    /// Flatten a (possibly nested) match pattern into a single
    /// `&&`-joined C condition plus ordered `(name, payload-expr)`
    /// bindings. A nested miss must fall through to the NEXT ARM —
    /// nested `if`s cannot express that (a miss inside would skip the
    /// whole else-if chain and silently yield unit), so every level's
    /// test joins the top condition. Emits pure payload-temp
    /// declarations into `out` (call before the arm's `if`); the caller
    /// declares each bound name over its temp inside. Returns `false`
    /// when the pattern can never match (unknown variant) — the caller
    /// skips the arm. Tuple patterns keep their current shape (outer
    /// tag only); or-patterns are pre-expanded and unreachable here.
    #[allow(clippy::too_many_arguments)]
    fn flatten_match_pat(
        &self,
        pat: &Pattern,
        scrut: &str,
        names: &mut NameCtx,
        out: &mut String,
        conds: &mut Vec<String>,
        binds: &mut Vec<(String, String)>,
        // If the scrutinee is a variable-mode enum, its name. Flat enums
        // use `scrut.tag == ZZ_ENUM_...` tag tests and read payloads from
        // `scrut.payload.<member_v>` instead of `zz_enum_is`/`zz_object_get_field`.
        flat_enum: Option<&str>,
    ) -> bool {
        match pat {
            Pattern::Binding { name, .. } => {
                // Binding to the whole scrutinee. For a flat enum the
                // scrutinee is a C struct, so box it into a zz_value first.
                let expr = if let Some(ename) = flat_enum {
                    self.box_enum_value(scrut, ename, names, out)
                } else {
                    scrut.to_string()
                };
                binds.push((name.name.clone(), expr));
                true
            }
            Pattern::Wildcard { .. } => true,
            Pattern::Variant { name, arg, .. } => {
                let vname = name.as_str();
                // Builtin tag test + extractor.
                let builtin = match vname {
                    "ok" => Some(("ZZ_RESULT_OK", "zz_match_ok")),
                    "err" => Some(("ZZ_RESULT_ERR", "zz_match_err")),
                    "some" => Some(("ZZ_OPTION_SOME", "zz_match_some")),
                    "none" => Some(("ZZ_OPTION_NONE", "")),
                    _ => None,
                };
                if let Some((tag, extractor)) = builtin {
                    conds.push(format!("{scrut}.tag == {tag}"));
                    if tag == "ZZ_OPTION_NONE" {
                        // `none` carries no payload (checker-enforced).
                        return true;
                    }
                    if let Some(inner) = arg {
                        if self.green_active() {
                            let (_, deref, _) = self.green_cell(
                                names,
                                "zz_value",
                                false,
                                out,
                                Some("_green_arena"),
                            );
                            out.push_str(&format!("        {deref} = {extractor}({scrut});\n"));
                            return self
                                .flatten_match_pat(inner, &deref, names, out, conds, binds, None);
                        }
                        let payload_tmp = names.fresh("_payload");
                        out.push_str(&format!(
                            "        zz_value {payload_tmp} = {extractor}({scrut});\n"
                        ));
                        return self.flatten_match_pat(
                            inner,
                            &payload_tmp,
                            names,
                            out,
                            conds,
                            binds,
                            None,
                        );
                    }
                    return true;
                }
                // User-enum tag test (possibly multi-candidate).
                if let Some(ename) = flat_enum {
                    // Flat variable-mode enum: tag is a direct struct field,
                    // payload is `scrut.payload.<member_v>`, boxed to zz_value.
                    let tag_const = self.enum_tag_const(ename, vname);
                    conds.push(format!("{scrut}.tag == {tag_const}"));
                    if let Some(inner) = arg {
                        let member = format!("{}_v", vname);
                        let field_expr = format!("({scrut}).payload.{member}");
                        // Payload element types (tuple payloads) or the single
                        // payload type, used to box each field to `zz_value`.
                        let payload_types: Option<Vec<zz_checker::Type>> = self
                            .variant_payload_type(ename, vname)
                            .and_then(|t| match t {
                                zz_checker::Type::Tuple(ts) => Some(ts.clone()),
                                _ => None,
                            });
                        let single_payload_type: Option<zz_checker::Type> = self
                            .variant_payload_type(ename, vname)
                            .and_then(|t| match t {
                                zz_checker::Type::Tuple(_) => None,
                                other => Some(other.clone()),
                            });
                        match inner.as_ref() {
                            Pattern::Tuple { pats, .. } => {
                                // Multi-field pattern .Op(k, p): extract
                                // value0, value1, ... from the anonymous
                                // struct payload `{ .f0 = ..., .f1 = ... }`.
                                for (i, p) in pats.iter().enumerate() {
                                    let elem_expr = format!("({field_expr}).f{i}");
                                    let pty = payload_types
                                        .as_ref()
                                        .and_then(|ts| ts.get(i).cloned())
                                        .unwrap_or(zz_checker::Type::Int);
                                    let boxed = self.box_flat_payload(&pty, &elem_expr, names, out);
                                    let field_tmp = if self.green_active() {
                                        let (_, deref, _) = self.green_cell(
                                            names,
                                            "zz_value",
                                            false,
                                            out,
                                            Some("_green_arena"),
                                        );
                                        out.push_str(&format!("        {deref} = {boxed};\n"));
                                        deref
                                    } else {
                                        let field_tmp = names.fresh("_field");
                                        out.push_str(&format!(
                                            "        zz_value {field_tmp} = {boxed};\n"
                                        ));
                                        field_tmp
                                    };
                                    if !self.flatten_match_pat(
                                        p, &field_tmp, names, out, conds, binds, None,
                                    ) {
                                        return false;
                                    }
                                }
                                true
                            }
                            _ => {
                                // Single-field pattern: box the payload to zz_value.
                                let pty = single_payload_type.unwrap_or(zz_checker::Type::Int);
                                let boxed = self.box_flat_payload(&pty, &field_expr, names, out);
                                let payload_tmp = if self.green_active() {
                                    let (_, deref, _) = self.green_cell(
                                        names,
                                        "zz_value",
                                        false,
                                        out,
                                        Some("_green_arena"),
                                    );
                                    out.push_str(&format!("        {deref} = {boxed};\n"));
                                    deref
                                } else {
                                    let payload_tmp = names.fresh("_payload");
                                    out.push_str(&format!(
                                        "        zz_value {payload_tmp} = {boxed};\n"
                                    ));
                                    payload_tmp
                                };
                                self.flatten_match_pat(
                                    inner,
                                    &payload_tmp,
                                    names,
                                    out,
                                    conds,
                                    binds,
                                    None,
                                )
                            }
                        }
                    } else {
                        true
                    }
                } else {
                    let cands = self.enum_candidates(vname);
                    if cands.is_empty() {
                        return false;
                    }
                    let or = cands
                        .iter()
                        .map(|q| format!("zz_enum_is(&{scrut}, \"{q}\")"))
                        .collect::<Vec<_>>()
                        .join(" || ");
                    conds.push(format!("({or})"));
                    if let Some(inner) = arg {
                        match inner.as_ref() {
                            Pattern::Tuple { pats, .. } => {
                                // Multi-field pattern .Op(k, p): extract
                                // value0, value1, ... and bind each element.
                                for (i, p) in pats.iter().enumerate() {
                                    let field_name = if pats.len() == 1 {
                                        "value".to_string()
                                    } else {
                                        format!("value{i}")
                                    };
                                    let field_tmp = if self.green_active() {
                                        let (_, deref, _) = self.green_cell(
                                            names,
                                            "zz_value",
                                            false,
                                            out,
                                            Some("_green_arena"),
                                        );
                                        out.push_str(&format!(
                                            "        {deref} = zz_object_get_field(&{scrut}, \"{field_name}\");\n"
                                        ));
                                        deref
                                    } else {
                                        let field_tmp = names.fresh("_field");
                                        out.push_str(&format!(
                                            "        zz_value {field_tmp} = zz_object_get_field(&{scrut}, \"{field_name}\");\n"
                                        ));
                                        field_tmp
                                    };
                                    if !self.flatten_match_pat(
                                        p, &field_tmp, names, out, conds, binds, None,
                                    ) {
                                        return false;
                                    }
                                }
                                true
                            }
                            _ => {
                                // Single-field pattern: extract "value" field
                                // (backward compatible with single-payload variants).
                                if self.green_active() {
                                    let (_, deref, _) = self.green_cell(
                                        names,
                                        "zz_value",
                                        false,
                                        out,
                                        Some("_green_arena"),
                                    );
                                    out.push_str(&format!(
                                        "        {deref} = zz_object_get_field(&{scrut}, \"value\");\n"
                                    ));
                                    return self.flatten_match_pat(
                                        inner, &deref, names, out, conds, binds, None,
                                    );
                                }
                                let payload_tmp = names.fresh("_payload");
                                out.push_str(&format!(
                                    "        zz_value {payload_tmp} = zz_object_get_field(&{scrut}, \"value\");\n"
                                ));
                                self.flatten_match_pat(
                                    inner,
                                    &payload_tmp,
                                    names,
                                    out,
                                    conds,
                                    binds,
                                    None,
                                )
                            }
                        }
                    } else {
                        true
                    }
                }
            }
            Pattern::Literal { value, .. } => {
                let lit_c = match value {
                    zz_frontend::ast::Lit::Int(v) => format!("zz_int({v})"),
                    zz_frontend::ast::Lit::Float(v) => {
                        let s = if *v == v.floor() && v.abs() < 1e15 {
                            format!("{v:.1}")
                        } else {
                            format!("{v}")
                        };
                        format!("zz_float({s})")
                    }
                    zz_frontend::ast::Lit::Bool(v) => {
                        format!("zz_bool({})", if *v { "true" } else { "false" })
                    }
                    zz_frontend::ast::Lit::Str(v) => Self::emit_str_literal_plain(v),
                };
                conds.push(format!("zz_truthy(zz_binop(ZZOP_EQ, {scrut}, {lit_c}))"));
                true
            }
            Pattern::Tuple { pats, .. } => {
                // Tuples erase to arrays on every engine: check the tag
                // and length, then bind element-wise (recursively, so
                // nested enums inside tuples keep working).
                //
                // Extraction is guarded by the same tag+len test inline:
                // flatten output runs up front for every arm (before any
                // arm condition is tested), so an unguarded `zz_array_get`
                // would dereference a non-array payload when the arm
                // doesn't match (native SIGSEGV — e.g. `describe(IntLit)`
                // running the `.Pair((a,b))` arm's unpack). The ternary
                // only calls into the array when the guard holds;
                // otherwise the temp is unit and the arm's conds fail.
                let guard = format!(
                    "({scrut}.tag == ZZ_ARRAY && zz_array_len({scrut}.arr) == {})",
                    pats.len()
                );
                conds.push(guard.clone());
                for (idx, p) in pats.iter().enumerate() {
                    // Element temps back bindings (read in the body), so
                    // they live in frame cells under green.
                    let elem_tmp = if self.green_active() {
                        let (_, deref, _) =
                            self.green_cell(names, "zz_value", false, out, Some("_green_arena"));
                        let err_tmp = names.fresh("_e");
                        out.push_str(&format!(
                            "        int {err_tmp} = 0;\n        {deref} = ({guard} ? zz_array_get({scrut}.arr, (zz_value){{ZZ_INT, {{.i = {idx}}}}}, &{err_tmp}) : zz_unit());\n"
                        ));
                        deref
                    } else {
                        let elem_tmp = names.fresh("_tup");
                        let err_tmp = names.fresh("_e");
                        out.push_str(&format!("        int {err_tmp} = 0;\n"));
                        out.push_str(&format!(
                            "        zz_value {elem_tmp} = ({guard} ? zz_array_get({scrut}.arr, (zz_value){{ZZ_INT, {{.i = {idx}}}}}, &{err_tmp}) : zz_unit());\n"
                        ));
                        elem_tmp
                    };
                    if !self.flatten_match_pat(p, &elem_tmp, names, out, conds, binds, flat_enum) {
                        return false;
                    }
                }
                true
            }
            // Or-patterns are expanded before matching.
            _ => true,
        }
    }

    pub(crate) fn emit_match(
        &self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let (scrut_val, scrut_borrowed) = match scrutinee {
            Expr::Ident { name, .. } if !self.green_active() => match names.lookup(name) {
                Some(cid) => (cid.to_string(), true),
                None => (self.emit_expr(scrutinee, names, out), false),
            },
            _ => (self.emit_expr(scrutinee, names, out), false),
        };
        // Green: scrutinee/result cross arm yields (resume may land
        // inside an arm); plain path keeps stack temps.
        let green_match = self.green_active();
        // Variable-mode enum scrutinees lower to flat tagged-union C structs
        // (`zz_enum_<mangled>`), not `zz_value`. Only treat as flat when the
        // value is flat at runtime: a flat local (`lookup_type` is `zz_enum_*`)
        // or a direct construction expression. Parameters and call results of
        // variable-enum type are boxed `zz_value` at the boundary.
        let flat_enum = self.ty_at(names, scrutinee.span()).and_then(|t| match t {
            zz_checker::Type::Enum(ename, _) if self.is_variable_enum(ename) => match scrutinee {
                Expr::Ident {
                    name: ident_name, ..
                } => names
                    .lookup_type(ident_name)
                    .map(|c| c.starts_with("zz_enum_"))
                    .unwrap_or(false)
                    .then_some(ename.clone()),
                Expr::Call { callee, .. } => {
                    if let Expr::Path { parts, .. } = callee.as_ref() {
                        if parts.len() >= 2 {
                            let head = parts[..parts.len() - 1].join(".");
                            let variant = parts.last().cloned().unwrap_or_default();
                            // Find enum by last-segment match (handles namespacing).
                            let ename_key = self
                                .tp
                                .enums
                                .keys()
                                .find(|k| k.split('.').next_back() == Some(head.as_str()));
                            if let Some(ename_key) = ename_key {
                                let sig = self.tp.enums.get(ename_key).unwrap();
                                if sig.variable && sig.variants.iter().any(|(v, _)| *v == variant) {
                                    return Some(ename_key.clone());
                                }
                            }
                        }
                    }
                    None
                }
                _ => None,
            },
            _ => None,
        });
        let scrut_tmp: String = if green_match {
            let ctype = flat_enum
                .as_ref()
                .map(|e| self.enum_c_type(e))
                .unwrap_or_else(|| "zz_value".to_string());
            let (_, deref, _) = self.green_cell(names, &ctype, false, out, Some("_green_arena"));
            deref
        } else {
            let scrut_tmp = names.fresh("_match");
            match &flat_enum {
                Some(ename) => {
                    // Flat variable-mode enum: declare as the tagged-union
                    // struct type, zero-initialized (no heap to release, so
                    // no cleanup attribute).
                    let ctype = self.enum_c_type(ename);
                    out.push_str(&format!("    {ctype} {scrut_tmp} = {{0}};\n"));
                    scrut_tmp
                }
                None => {
                    if scrut_borrowed {
                        // Borrowed from a local ident: no cleanup needed — we
                        // don't own a share, the original binding releases it.
                        out.push_str(&format!("    zz_value {scrut_tmp} = zz_unit();\n"));
                    } else {
                        // Owned temp: release on every exit path.
                        out.push_str(&format!(
                            "    zz_value {scrut_tmp} __attribute__((cleanup(zz_release))) = zz_unit();\n"
                        ));
                    }
                    scrut_tmp
                }
            }
        };
        let boxed = flat_enum
            .as_ref()
            .map(|_| scrut_val.clone())
            .unwrap_or_else(|| box_scalar_operand(scrutinee, names, &scrut_val));
        out.push_str(&format!("    {scrut_tmp} = {boxed};\n"));

        let scrut_type = scalar_operand_type(scrutinee, names);
        let scrut_raw = flat_enum
            .as_ref()
            .map(|_| scrut_tmp.clone())
            .unwrap_or_else(|| {
                scalar_operand_c(scrutinee, names).unwrap_or_else(|| scrut_val.clone())
            });

        let result_tmp: String = if green_match {
            let (_, deref, _) =
                self.green_cell(names, "zz_value", false, out, Some("_green_arena"));
            out.push_str(&format!("    {deref} = zz_unit();\n"));
            deref
        } else {
            let result_tmp = names.fresh("_mresult");
            // Arms assign to result_tmp (often via `zz_clone`, bumping
            // refcounts of refcounted payloads). Attach a cleanup attribute
            // so the temporary is released on every exit path — fall-through,
            // arm `break`/`continue`, early `return`/`?`, and loop iteration
            // end. Without this, a statement-position match inside a loop
            // leaks the clone refcount, making the matched container appear
            // non-uniquely-owned on subsequent iterations and causing
            // `zz_vec_append` to skip in-place pushes (#692).
            out.push_str(&format!(
                "    zz_value {result_tmp} __attribute__((cleanup(zz_release))) = zz_unit();\n"
            ));
            result_tmp
        };

        // Desugar or-patterns (`a | b`) into separate arms sharing the
        // same body/guard, expanding nested ors (variant args, tuples).
        fn expand_pat(pat: &Pattern) -> Vec<Pattern> {
            match pat {
                Pattern::Or { pats, .. } => pats.iter().flat_map(expand_pat).collect(),
                Pattern::Variant {
                    name,
                    arg: Some(a),
                    span,
                    node_id,
                } => {
                    let inner = expand_pat(a);
                    if inner.len() <= 1 {
                        vec![pat.clone()]
                    } else {
                        inner
                            .into_iter()
                            .map(|e| Pattern::Variant {
                                name: name.clone(),
                                arg: Some(Box::new(e)),
                                span: *span,
                                node_id: *node_id,
                            })
                            .collect()
                    }
                }
                Pattern::Variant { .. } => vec![pat.clone()],
                Pattern::Tuple {
                    pats,
                    span,
                    node_id,
                } => {
                    let mut acc: Vec<Vec<Pattern>> = vec![Vec::new()];
                    for p in pats {
                        let exp = expand_pat(p);
                        let mut next = Vec::new();
                        for prefix in &acc {
                            for e in &exp {
                                let mut v = prefix.clone();
                                v.push(e.clone());
                                next.push(v);
                            }
                        }
                        acc = next;
                    }
                    if acc.len() <= 1 {
                        vec![pat.clone()]
                    } else {
                        acc.into_iter()
                            .map(|v| Pattern::Tuple {
                                pats: v,
                                span: *span,
                                node_id: *node_id,
                            })
                            .collect()
                    }
                }
                _ => vec![pat.clone()],
            }
        }
        let mut flat: Vec<MatchArm> = Vec::new();
        for arm in arms {
            for p in expand_pat(&arm.pat) {
                flat.push(MatchArm {
                    pat: p,
                    guard: arm.guard.clone(),
                    body: arm.body.clone(),
                    span: arm.span,
                    node_id: arm.node_id,
                });
            }
        }

        // Guard-hoisted payload declarations (see helpers above):
        // emitted here, before the arm chain, so every arm condition is
        // in textual scope. Each arm registers its own binding just
        // before its guard (via `bind_existing`); the scope pops after
        // the chain.
        names.push_scope();
        let mut guard_hoists: Vec<Option<(String, String, String)>> =
            Vec::with_capacity(flat.len());
        for arm in flat.iter() {
            guard_hoists.push(self.guard_hoist_for_arm(arm, scrutinee, &scrut_tmp, names, out));
        }

        // Flattened nested patterns (see helper): every level's test
        // joins the arm condition so a nested miss falls through to the
        // next arm (nested `if`s would swallow the miss). Payload temps
        // are pure declarations, safe to emit up front; per-arm binding
        // declarations stay inside. `skip` marks never-matching arms
        // (unknown variant) exactly as before.
        struct FlatPat {
            conds: Vec<String>,
            binds: Vec<(String, String)>,
            skip: bool,
        }
        let mut flat_pats: Vec<FlatPat> = Vec::with_capacity(flat.len());
        for arm in flat.iter() {
            match &arm.pat {
                Pattern::Variant { .. } | Pattern::Tuple { .. } => {
                    let mut conds = Vec::new();
                    let mut binds = Vec::new();
                    let ok = self.flatten_match_pat(
                        &arm.pat,
                        &scrut_tmp,
                        names,
                        out,
                        &mut conds,
                        &mut binds,
                        flat_enum.as_deref(),
                    );
                    flat_pats.push(FlatPat {
                        conds,
                        binds,
                        skip: !ok,
                    });
                }
                _ => flat_pats.push(FlatPat {
                    conds: Vec::new(),
                    binds: Vec::new(),
                    skip: false,
                }),
            }
        }

        // Hoist `Binding`-arm declarations to match level (before the `if`
        // chain). Declaring a Binding arm's scrutinee inside that arm's own
        // block — which only opens *after* the previous arm's `else if` —
        // leaves the identifier out of scope for later arms
        // (`use of undeclared identifier 'vN'`, Bug 2). Hoisting makes the
        // binding visible to every arm's guard and body; per-arm
        // `bind_existing` registers it in the arm scope so lookup resolves
        // the right arm's declaration.
        let mut binding_cids: Vec<(String, String)> = Vec::new();
        for arm in flat.iter() {
            if let Pattern::Binding { name, .. } = &arm.pat {
                if binding_cids.iter().any(|(n, _)| n == &name.name) {
                    continue;
                }
                let cid = names.fresh("v");
                let scrut_expr = if let Some(ename) = &flat_enum {
                    self.box_enum_value(&scrut_tmp, ename, names, out)
                } else {
                    scrut_tmp.clone()
                };
                out.push_str(&format!("        zz_value {cid} = {scrut_expr};\n"));
                if let Some(pty) = self.ty_at(names, scrutinee.span()).cloned() {
                    names.checker_types.insert(name.name.clone(), pty);
                }
                binding_cids.push((name.name.clone(), cid));
            }
        }

        for (i, arm) in flat.iter().enumerate() {
            let is_last_arm = i == flat.len() - 1;
            let arm_needs_else_prefix = i > 0;
            let arm_closes_block = match &arm.pat {
                Pattern::Binding { .. }
                | Pattern::Wildcard { .. }
                | Pattern::Variant { .. }
                | Pattern::Literal { .. }
                | Pattern::Tuple { .. } => arm.guard.is_none() && is_last_arm,
                _ => false,
            };

            match &arm.pat {
                Pattern::Variant { name, .. } => {
                    // Lexical scope for arm bindings (same push/pop_scope
                    // discipline as value blocks).
                    names.push_scope();
                    // Guard-hoisted payload binding for this arm (emitted
                    // before the chain): register it so the guard below
                    // resolves the right arm's declaration.
                    if let Some(Some((bname, cid, ctype))) = guard_hoists.get(i) {
                        names.bind_existing(bname, cid.clone(), ctype);
                    }
                    // User-enum variant: flattened conditions from the
                    // pre-loop pass (nested misses fall through).
                    if !matches!(name.as_str(), "ok" | "err" | "some" | "none") {
                        let fp = &flat_pats[i];
                        if fp.skip {
                            names.pop_scope();
                            continue;
                        }
                        let cond = fp.conds.join(" && ");
                        let full_cond = if let Some(guard_expr) = &arm.guard {
                            let guard_c =
                                emit_guard_expr(guard_expr, names, &scrut_raw, scrut_type);
                            format!("{cond} && ({guard_c})")
                        } else {
                            cond
                        };
                        if arm_needs_else_prefix {
                            out.push_str(&format!("    }} else if ({full_cond}) {{\n"));
                        } else {
                            out.push_str(&format!("    if ({full_cond}) {{\n"));
                        }
                        // Declare the flattened bindings over their
                        // pre-emitted payload temps.
                        for (bname, pexpr) in &fp.binds {
                            if self.green_active() {
                                let (ptr, deref, n) = self.green_cell(
                                    names,
                                    "zz_value",
                                    false,
                                    out,
                                    Some("_green_arena"),
                                );
                                out.push_str(&format!("        {deref} = {pexpr};\n"));
                                names.enter_cell(bname, &ptr, &deref, "zz_value", n);
                            } else {
                                let cid = names.enter(bname);
                                out.push_str(&format!("        zz_value {cid} = {pexpr};\n"));
                            }
                        }
                        let arm_val = self.emit_tail_value(&arm.body, names, out);
                        out.push_str(&format!("        {result_tmp} = {arm_val};\n"));
                        names.pop_scope();
                        if arm_closes_block {
                            out.push_str("    }\n");
                        }
                        continue;
                    }
                    // Builtin variant: flattened conditions from the
                    // pre-loop pass (nested misses fall through, same as
                    // the enum arm above).
                    let fp = &flat_pats[i];
                    if fp.skip {
                        names.pop_scope();
                        continue;
                    }
                    let cond = fp.conds.join(" && ");
                    let full_cond = if let Some(guard_expr) = &arm.guard {
                        let guard_c = emit_guard_expr(guard_expr, names, &scrut_raw, scrut_type);
                        format!("{cond} && ({guard_c})")
                    } else {
                        cond
                    };
                    if arm_needs_else_prefix {
                        out.push_str(&format!("    }} else if ({full_cond}) {{\n"));
                    } else {
                        out.push_str(&format!("    if ({full_cond}) {{\n"));
                    }
                    // Record the payload type for method dispatch: without
                    // this, calls on match-bound handles (e.g.
                    // `.ok(ss) => ss.read_line()`) lose their receiver
                    // type and misroute to another namespace's same-named
                    // native on AOT (the VM dispatches on the live value
                    // tag, so only native diverged). Single-binding arms
                    // only; nested payloads keep the old behavior.
                    let arm_payload_ty: Option<zz_checker::Type> = if fp.binds.len() == 1 {
                        self.ty_at(names, scrutinee.span()).and_then(|ty| {
                            match (ty, name.as_str()) {
                                (zz_checker::Type::Option(inner), "some") => {
                                    Some(inner.as_ref().clone())
                                }
                                (zz_checker::Type::Result(ok, _), "ok") => {
                                    Some(ok.as_ref().clone())
                                }
                                (zz_checker::Type::Result(_, err), "err") => {
                                    Some(err.as_ref().clone())
                                }
                                _ => None,
                            }
                        })
                    } else {
                        None
                    };
                    // Scalar payloads unbox into a raw C local so arithmetic
                    // on the binding stays raw (no zz_binop per use).
                    let payload_scalar: Option<(&'static str, &'static str)> = match &arm_payload_ty
                    {
                        Some(zz_checker::Type::Int) => Some(("int64_t", ".i")),
                        Some(zz_checker::Type::Float) => Some(("double", ".f")),
                        Some(zz_checker::Type::Bool) => Some(("bool", ".b")),
                        _ => None,
                    };
                    for (bname, pexpr) in &fp.binds {
                        if let Some(pty) = arm_payload_ty.clone() {
                            names.checker_types.insert(bname.clone(), pty);
                        }
                        if self.green_active() {
                            let (ptr, deref, n) = self.green_cell(
                                names,
                                "zz_value",
                                false,
                                out,
                                Some("_green_arena"),
                            );
                            out.push_str(&format!("        {deref} = {pexpr};\n"));
                            names.enter_cell(bname, &ptr, &deref, "zz_value", n);
                        } else if let Some((ctype, field)) = payload_scalar {
                            let cid = names.enter_with_type(bname, ctype);
                            out.push_str(&format!("        {ctype} {cid} = ({pexpr}){field};\n"));
                        } else {
                            let cid = names.enter(bname);
                            out.push_str(&format!("        zz_value {cid} = {pexpr};\n"));
                        }
                    }
                    let arm_val = self.emit_tail_value(&arm.body, names, out);
                    out.push_str(&format!("        {result_tmp} = {arm_val};\n"));
                    names.pop_scope();
                    if arm_closes_block {
                        out.push_str("    }\n");
                    }
                }
                Pattern::Binding { name, .. } => {
                    // Lexical scope for the arm binding (same
                    // push/pop_scope discipline as value blocks).
                    names.push_scope();
                    // Binding the whole scrutinee. For a flat enum the
                    // scrutinee is a C struct, so box it into a zz_value first.
                    // Green: the binding outlives a suspend in the arm body
                    // (resume jumps over this declaration) — frame cell,
                    // mirroring `emit_pattern_bind`. Non-green bindings were
                    // hoisted to match level by the pass above so they are in
                    // scope for every arm's guard and body (Bug 2).
                    if self.green_active() {
                        let scrut_expr = if let Some(ename) = &flat_enum {
                            self.box_enum_value(&scrut_tmp, ename, names, out)
                        } else {
                            scrut_tmp.clone()
                        };
                        let (ptr, deref, n) = self.green_cell(names, "zz_value", true, out, None);
                        out.push_str(&format!("        {deref} = {scrut_expr};\n"));
                        names.enter_cell(&name.name, &ptr, &deref, "zz_value", n);
                    } else {
                        let cid = binding_cids
                            .iter()
                            .find(|(n, _)| n == &name.name)
                            .map(|(_, c)| c.clone())
                            .expect("Binding arm declaration was hoisted to match level");
                        names.bind_existing(&name.name, cid, "zz_value");
                    }

                    if let Some(guard_expr) = &arm.guard {
                        let guard_c = emit_guard_expr(guard_expr, names, &scrut_raw, scrut_type);
                        if arm_needs_else_prefix {
                            out.push_str(&format!("    }} else if ({guard_c}) {{\n"));
                        } else {
                            out.push_str(&format!("    if ({guard_c}) {{\n"));
                        }
                    } else {
                        if arm_needs_else_prefix {
                            out.push_str("    } else {\n");
                        } else {
                            out.push_str("    {\n");
                        }
                    }
                    let arm_val = self.emit_tail_value(&arm.body, names, out);
                    out.push_str(&format!("        {result_tmp} = {arm_val};\n"));
                    names.pop_scope();
                    if arm_closes_block {
                        out.push_str("    }\n");
                    }
                }
                Pattern::Wildcard { .. } => {
                    // Lexical scope for declarations in the arm body.
                    names.push_scope();
                    if let Some(guard_expr) = &arm.guard {
                        let guard_c = emit_guard_expr(guard_expr, names, &scrut_raw, scrut_type);
                        if arm_needs_else_prefix {
                            out.push_str(&format!("    }} else if ({guard_c}) {{\n"));
                        } else {
                            out.push_str(&format!("    if ({guard_c}) {{\n"));
                        }
                    } else {
                        if arm_needs_else_prefix {
                            out.push_str("    } else {\n");
                        } else {
                            out.push_str("    {\n");
                        }
                    }
                    let arm_val = self.emit_tail_value(&arm.body, names, out);
                    out.push_str(&format!("        {result_tmp} = {arm_val};\n"));
                    names.pop_scope();
                    if arm_closes_block {
                        out.push_str("    }\n");
                    }
                }
                Pattern::Literal { value, .. } => {
                    // Lexical scope for declarations in the arm body.
                    names.push_scope();
                    let lit_c = match value {
                        zz_frontend::ast::Lit::Int(v) => format!("zz_int({v})"),
                        zz_frontend::ast::Lit::Float(v) => {
                            let s = if *v == v.floor() && v.abs() < 1e15 {
                                format!("{v:.1}")
                            } else {
                                format!("{v}")
                            };
                            format!("zz_float({s})")
                        }
                        zz_frontend::ast::Lit::Bool(v) => {
                            format!("zz_bool({})", if *v { "true" } else { "false" })
                        }
                        zz_frontend::ast::Lit::Str(v) => Self::emit_str_literal_plain(v),
                    };
                    let cond = format!("zz_truthy(zz_binop(ZZOP_EQ, {scrut_tmp}, {lit_c}))");
                    let full_cond = if let Some(guard_expr) = &arm.guard {
                        let guard_c = emit_guard_expr(guard_expr, names, &scrut_raw, scrut_type);
                        format!("{cond} && ({guard_c})")
                    } else {
                        cond
                    };
                    if arm_needs_else_prefix {
                        out.push_str(&format!("    }} else if ({full_cond}) {{\n"));
                    } else {
                        out.push_str(&format!("    if ({full_cond}) {{\n"));
                    }
                    let arm_val = self.emit_tail_value(&arm.body, names, out);
                    out.push_str(&format!("        {result_tmp} = {arm_val};\n"));
                    names.pop_scope();
                    if arm_closes_block {
                        out.push_str("    }\n");
                    }
                }
                Pattern::Tuple { .. } => {
                    // Tuple pattern: tag+len condition + element bindings
                    // were flattened in the pre-loop pass (element temps
                    // pre-emitted there). Bind each name over its temp,
                    // emit the arm body, then close the block if this is
                    // the terminal arm.
                    names.push_scope();
                    let fp = &flat_pats[i];
                    if fp.skip {
                        names.pop_scope();
                        continue;
                    }
                    let cond = fp.conds.join(" && ");
                    let full_cond = if let Some(guard_expr) = &arm.guard {
                        let guard_c = emit_guard_expr(guard_expr, names, &scrut_raw, scrut_type);
                        format!("{cond} && ({guard_c})")
                    } else {
                        cond
                    };
                    if arm_needs_else_prefix {
                        out.push_str(&format!("    }} else if ({full_cond}) {{\n"));
                    } else {
                        out.push_str(&format!("    if ({full_cond}) {{\n"));
                    }
                    for (bname, pexpr) in &fp.binds {
                        if self.green_active() {
                            let (ptr, deref, n) = self.green_cell(
                                names,
                                "zz_value",
                                false,
                                out,
                                Some("_green_arena"),
                            );
                            out.push_str(&format!("        {deref} = {pexpr};\n"));
                            names.enter_cell(bname, &ptr, &deref, "zz_value", n);
                        } else {
                            let cid = names.enter(bname);
                            out.push_str(&format!("        zz_value {cid} = {pexpr};\n"));
                        }
                    }
                    let arm_val = self.emit_tail_value(&arm.body, names, out);
                    out.push_str(&format!("        {result_tmp} = {arm_val};\n"));
                    names.pop_scope();
                    if arm_closes_block {
                        out.push_str("    }\n");
                    }
                }
                Pattern::Or { .. } => {
                    // Unreachable: or-patterns are expanded into separate
                    // arms above.
                    out.push_str("    // unsupported match pattern (or)\n");
                }
            }
        }
        names.pop_scope();
        // Arm join: arms are exclusive paths that may bind the same name
        // to different literals, so post-`match` literal knowledge is
        // unsound — downstream reads re-evaluate at runtime.
        names.clear_array_lens();
        result_tmp
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use zz_frontend::ast::{BinOp, UnOp};
    use zz_frontend::span::Span;

    fn int_expr(v: i64) -> Expr {
        Expr::Int {
            value: v,
            span: Span::new(0, 0),
            node_id: zz_frontend::ast::NodeId::default(),
        }
    }
    fn bool_expr(v: bool) -> Expr {
        Expr::Bool {
            value: v,
            span: Span::new(0, 0),
            node_id: zz_frontend::ast::NodeId::default(),
        }
    }
    fn str_lit(s: &str) -> Expr {
        Expr::Str {
            value: s.to_string(),
            span: Span::new(0, 0),
            node_id: zz_frontend::ast::NodeId::default(),
        }
    }

    #[test]
    fn fold_int_arith_wraps() {
        assert_eq!(
            fold_bin(BinOp::Add, &ConstValue::Int(2), &ConstValue::Int(3)),
            Some(ConstValue::Int(5))
        );
        assert_eq!(
            fold_bin(BinOp::Mul, &ConstValue::Int(2), &ConstValue::Int(3)),
            Some(ConstValue::Int(6))
        );
        // Wrapping arithmetic: i64::MAX + 1 = i64::MIN
        assert_eq!(
            fold_bin(BinOp::Add, &ConstValue::Int(i64::MAX), &ConstValue::Int(1)),
            Some(ConstValue::Int(i64::MIN))
        );
    }

    #[test]
    fn fold_int_div_rem_trap_not_folded() {
        assert_eq!(
            fold_bin(BinOp::Div, &ConstValue::Int(1), &ConstValue::Int(0)),
            None
        );
        assert_eq!(
            fold_bin(BinOp::Div, &ConstValue::Int(i64::MIN), &ConstValue::Int(-1)),
            None
        );
        assert_eq!(
            fold_bin(BinOp::Rem, &ConstValue::Int(1), &ConstValue::Int(0)),
            None
        );
        // Negative int exponent is a runtime error.
        assert_eq!(
            fold_bin(BinOp::Pow, &ConstValue::Int(2), &ConstValue::Int(-1)),
            None
        );
        // Negative shift count is a runtime error.
        assert_eq!(
            fold_bin(BinOp::Shl, &ConstValue::Int(1), &ConstValue::Int(-1)),
            None
        );
    }

    #[test]
    fn fold_float_ieee_div_by_zero_folds_to_inf() {
        assert_eq!(
            fold_bin(BinOp::Div, &ConstValue::Float(1.0), &ConstValue::Float(0.0)),
            Some(ConstValue::Float(f64::INFINITY))
        );
        assert_eq!(
            fold_bin(BinOp::Add, &ConstValue::Float(1.5), &ConstValue::Float(2.5)),
            Some(ConstValue::Float(4.0))
        );
    }

    #[test]
    fn fold_mixed_int_float_promotes() {
        assert_eq!(
            fold_bin(BinOp::Add, &ConstValue::Int(2), &ConstValue::Float(3.5)),
            Some(ConstValue::Float(5.5))
        );
    }

    #[test]
    fn fold_str_concat_and_compare() {
        assert_eq!(
            fold_bin(
                BinOp::Add,
                &ConstValue::Str("hi".into()),
                &ConstValue::Str(" there".into())
            ),
            Some(ConstValue::Str("hi there".into()))
        );
        assert_eq!(
            fold_bin(
                BinOp::Eq,
                &ConstValue::Str("a".into()),
                &ConstValue::Str("b".into())
            ),
            Some(ConstValue::Bool(false))
        );
        // String subtract is a runtime error → not folded.
        assert_eq!(
            fold_bin(
                BinOp::Sub,
                &ConstValue::Str("a".into()),
                &ConstValue::Str("b".into())
            ),
            None
        );
    }

    #[test]
    fn fold_bool_comparison_and_logical() {
        // VM `eval_binary` raises on bool ordering → not folded.
        assert_eq!(
            fold_bin(BinOp::Lt, &ConstValue::Bool(false), &ConstValue::Bool(true)),
            None
        );
        assert_eq!(
            fold_bin(BinOp::Gt, &ConstValue::Bool(true), &ConstValue::Bool(false)),
            None
        );
        assert_eq!(
            fold_bin(BinOp::Le, &ConstValue::Bool(false), &ConstValue::Bool(true)),
            None
        );
        assert_eq!(
            fold_bin(BinOp::Ge, &ConstValue::Bool(true), &ConstValue::Bool(false)),
            None
        );
        assert_eq!(
            fold_bin(
                BinOp::And,
                &ConstValue::Bool(true),
                &ConstValue::Bool(false)
            ),
            Some(ConstValue::Bool(false))
        );
        assert_eq!(
            fold_bin(
                BinOp::Or,
                &ConstValue::Bool(false),
                &ConstValue::Bool(false)
            ),
            Some(ConstValue::Bool(false))
        );
    }

    #[test]
    fn fold_unary_neg_not_bitnot() {
        assert_eq!(
            fold_unary(UnOp::Neg, &ConstValue::Int(5)),
            Some(ConstValue::Int(-5))
        );
        assert_eq!(
            fold_unary(UnOp::Neg, &ConstValue::Float(5.5)),
            Some(ConstValue::Float(-5.5))
        );
        assert_eq!(
            fold_unary(UnOp::Not, &ConstValue::Bool(true)),
            Some(ConstValue::Bool(false))
        );
        assert_eq!(
            fold_unary(UnOp::BitNot, &ConstValue::Int(0xFF)),
            Some(ConstValue::Int(!0xFF))
        );
        // Type mismatches are runtime errors → not folded.
        assert_eq!(fold_unary(UnOp::Not, &ConstValue::Int(5)), None);
        assert_eq!(fold_unary(UnOp::BitNot, &ConstValue::Bool(true)), None);
    }

    #[test]
    fn fold_constant_expr_literals() {
        let names = NameCtx::new();
        assert_eq!(
            fold_constant_expr(BinOp::Add, &int_expr(2), &int_expr(3), &names),
            Some("zz_int(5)".to_string())
        );
        assert_eq!(
            fold_constant_expr(BinOp::Mul, &int_expr(3), &int_expr(4), &names),
            Some("zz_int(12)".to_string())
        );
    }

    #[test]
    fn fold_constant_expr_div_zero_not_folded() {
        let names = NameCtx::new();
        assert_eq!(
            fold_constant_expr(BinOp::Div, &int_expr(1), &int_expr(0), &names),
            None
        );
    }

    #[test]
    fn fold_constant_expr_nested() {
        let names = NameCtx::new();
        // 2 + 3 * 4 → 2 + 12 → 14
        let inner = Expr::Binary {
            op: BinOp::Mul,
            left: Box::new(int_expr(3)),
            right: Box::new(int_expr(4)),
            span: Span::new(0, 0),
            node_id: zz_frontend::ast::NodeId::default(),
        };
        assert_eq!(
            fold_constant_expr(BinOp::Add, &int_expr(2), &inner, &names),
            Some("zz_int(14)".to_string())
        );
        // "hello" + " world" → "hello world"
        assert_eq!(
            fold_constant_expr(BinOp::Add, &str_lit("hello"), &str_lit(" world"), &names,),
            Some(r#"zz_str_static("hello world")"#.to_string())
        );
    }

    #[test]
    fn unary_folding() {
        let names = NameCtx::new();
        assert_eq!(
            fold_constant_unary(UnOp::Neg, &int_expr(5), &names),
            Some("zz_int(-5)".to_string())
        );
        assert_eq!(
            fold_constant_unary(UnOp::Not, &bool_expr(true), &names),
            Some("zz_bool(false)".to_string())
        );
        assert_eq!(
            fold_constant_unary(UnOp::BitNot, &int_expr(0xFF), &names),
            Some("zz_int(-256)".to_string())
        );
    }

    #[test]
    fn const_propagation_through_variable() {
        let mut names = NameCtx::new();
        names.set_const_val(
            "x",
            ConstVal {
                value: ConstValue::Int(5),
            },
        );
        // y := x + 1 folds x to 5 → 6
        assert_eq!(
            fold_constant_expr(
                BinOp::Add,
                &Expr::Ident {
                    name: "x".to_string(),
                    span: Span::new(0, 0),
                    node_id: zz_frontend::ast::NodeId::default(),
                },
                &int_expr(1),
                &names,
            ),
            Some("zz_int(6)".to_string())
        );
    }

    #[test]
    fn emit_const_forms() {
        assert_eq!(emit_const(&ConstValue::Int(14)), "zz_int(14)");
        assert_eq!(emit_const(&ConstValue::Bool(true)), "zz_bool(true)");
        assert_eq!(
            emit_const(&ConstValue::Str("ab".into())),
            r#"zz_str_static("ab")"#
        );
        assert_eq!(emit_const(&ConstValue::Float(1.5)), "zz_float(1.5)");
        // Non-finite floats have no standard C identifier; emit the same
        // expressions the C runtime uses (matching math_const_c_literal).
        assert_eq!(
            emit_const(&ConstValue::Float(f64::NAN)),
            "zz_float(0.0/0.0)"
        );
        assert_eq!(
            emit_const(&ConstValue::Float(f64::INFINITY)),
            "zz_float(1.0/0.0)"
        );
        assert_eq!(
            emit_const(&ConstValue::Float(f64::NEG_INFINITY)),
            "zz_float(-1.0/0.0)"
        );
    }

    #[test]
    fn lowering_folds_2_plus_3_times_4_to_14() {
        let c = lower_src("func main() { println(2 + 3 * 4) }");
        assert!(
            c.contains("zz_int(14)"),
            "expected folded zz_int(14) in lowered C:\n{c}"
        );
        // The user `main` body must fold the constant expression to
        // `zz_int(14)` rather than emitting `zz_binop(...)`. The embedded
        // runtime legitimately uses zz_binop, so scope the check to main's
        // body (from its signature to the end of the source).
        let main_body = c[c.find("zz_fn_main_").unwrap()..].to_string();
        assert!(
            !main_body.contains("zz_binop("),
            "unexpected zz_binop in main body:\n{main_body}"
        );
    }

    /// Lower `src` to C via the full HIR→C pipeline (mirrors zz_codegen's
    /// `lower_c` test helper).
    fn lower_src(src: &str) -> String {
        let parsed = zz_frontend::parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        let funcs = zz_stdlib::stdlib_funcs();
        let res = zz_hir::build_program(
            &parsed.program,
            HashMap::new(),
            funcs,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        assert!(
            res.diagnostics.is_empty(),
            "check errors: {:?}",
            res.diagnostics
        );
        let tp = res.program;
        let (pruned, reach) = zz_hir::dce(&tp, "main");
        let lowerer = Lowerer::new(
            reach.funcs.clone(),
            reach.natives.clone(),
            "main".into(),
            pruned.clone(),
        );
        lowerer.lower().source
    }
}
