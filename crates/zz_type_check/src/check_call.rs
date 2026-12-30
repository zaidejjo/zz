//! Call-expression type-checking helpers extracted from `check_call`.
//! Free functions following the `definite_assignment.rs` pattern.

use crate::check_stmt::find_union_violation;
use crate::ScopeOps as _;
use crate::TypeCheckOps;
use zz_checker_core::{
    is_std_module_head, lookup_std_key, meta_for, trait_type_key, Checker, FuncSig, Resolution,
};
use zz_diag_core::{DiagKind, FixIt};
use zz_http_routes::is_route_method;
use zz_infer::{subst as infer_subst, InferOps};
use zz_lints::http_lint::HttpLintOps;
use zz_sigs::enums::EnumOps;
use zz_span_ast::ast::{Expr, Ident, NodeId};
use zz_span_ast::span::Span;
use zz_structs::StructOps;
use zz_suggest::{
    common_prefix_len_ci, signature_fit_for, suggest_ranked, suggest_top3, RankSignals,
};
use zz_types::Type;
use zz_unify::{Unifier, UnifyError};

/// Check math constants are values, not functions: `math.PI()` is always an
/// error — use bare `math.PI`.
pub(crate) fn check_call_math_const(
    checker: &mut Checker,
    name: &str,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
) -> Option<Type> {
    if checker.is_math_const(name) && checker.funcs.contains_key(name) {
        checker.used_names.insert(name.to_string());
        for arg in args {
            checker.check_expr(arg);
        }
        for (_, val) in named {
            checker.check_expr(val);
        }
        let mut diag = DiagKind::UnknownFunction {
            name: name.to_string(),
            span,
            custom_message: Some(format!(
                "cannot call `{name}`: it is a numeric constant value, remove the `()`"
            )),
        }
        .into_raw();
        diag.span = Some(span);
        checker.errors.push(diag);
        return Some(Type::Float);
    }
    None
}

/// Removed/renamed stdlib APIs, checked table-driven so each arm doesn't
/// repeat the "check args, report error, return type" boilerplate.
/// Entries are consulted only when `name` does not resolve to a known
/// function (so real `pg.query` after `import std.sqlz.postgres as pg`
/// still resolves through the signature table).
static REMOVED_APIS: &[RemovedApi] = &[
    RemovedApi {
        names: &["vec.append", "std.vec.append", "append"],
        replacement: "vec.push(v, x) or the method form xs.push(x)",
        ret: RemovedRet::Array,
    },
    RemovedApi {
        names: &["pg.query", "postgres.query", "my.query", "mysql.query"],
        replacement: "pg.query(..) / my.query(..)",
        ret: RemovedRet::Array,
    },
    RemovedApi {
        names: &["pg.exec", "postgres.exec", "my.exec", "mysql.exec"],
        replacement: "pg.query(..) / my.query(..)",
        ret: RemovedRet::Int,
    },
    RemovedApi {
        names: &["std.env.unset", "env.unset"],
        replacement: "env.remove(key)",
        ret: RemovedRet::Unit,
    },
    RemovedApi {
        names: &[
            "std.fs.read_file",
            "fs.read_file",
            "std.fs.read_to_string",
            "fs.read_to_string",
        ],
        replacement: "std.fs.read",
        ret: RemovedRet::ResultStrStr,
    },
    RemovedApi {
        names: &["std.fs.write_file", "fs.write_file"],
        replacement: "std.fs.write",
        ret: RemovedRet::ResultUnitStr,
    },
    RemovedApi {
        names: &["std.fs.remove_file", "fs.remove_file"],
        replacement: "std.fs.remove",
        ret: RemovedRet::ResultUnitStr,
    },
    RemovedApi {
        names: &["std.fs.readdir", "fs.readdir"],
        replacement: "std.fs.read_dir",
        ret: RemovedRet::ResultArrayStr,
    },
    RemovedApi {
        names: &["std.fs.rename", "fs.rename"],
        replacement: "fs.move(src, dst)",
        ret: RemovedRet::ResultUnitStr,
    },
    RemovedApi {
        names: &["std.net.tcp_close", "net.tcp_close", "tcp_close"],
        replacement: "stream.close() / stream.shutdown()",
        ret: RemovedRet::ResultUnitStr,
    },
    RemovedApi {
        names: &["std.bytes.len", "bytes.len"],
        replacement: "len",
        ret: RemovedRet::Int,
    },
    RemovedApi {
        names: &["std.time.sleep_ms", "time.sleep_ms"],
        replacement: "time.sleep(d)",
        ret: RemovedRet::Unit,
    },
    RemovedApi {
        names: &["std.time.sleep_micros", "time.sleep_micros"],
        replacement: "time.sleep(d)",
        ret: RemovedRet::Unit,
    },
    RemovedApi {
        names: &["std.time.to_micros", "time.to_micros"],
        replacement: "d.as_micros()",
        ret: RemovedRet::Int,
    },
    RemovedApi {
        names: &["std.time.to_millis", "time.to_millis"],
        replacement: "d.as_millis()",
        ret: RemovedRet::Int,
    },
    RemovedApi {
        names: &["std.time.to_secs", "time.to_secs"],
        replacement: "d.as_secs()",
        ret: RemovedRet::Int,
    },
    RemovedApi {
        names: &["std.time.to_nanos", "time.to_nanos"],
        replacement: "d.as_nanos()",
        ret: RemovedRet::Int,
    },
];

struct RemovedApi {
    names: &'static [&'static str],
    replacement: &'static str,
    ret: RemovedRet,
}

#[derive(Clone, Copy)]
enum RemovedRet {
    Unit,
    Int,
    Array,
    /// `Result<Str, Str>`
    ResultStrStr,
    /// `Result<Unit, Str>`
    ResultUnitStr,
    /// `Result<Array<Str>, Str>`
    ResultArrayStr,
}

impl RemovedRet {
    fn to_type(self, unifier: &mut Unifier) -> Type {
        match self {
            RemovedRet::Unit => Type::Unit,
            RemovedRet::Int => Type::Int,

            RemovedRet::Array => Type::Array(Box::new(unifier.fresh_var())),
            RemovedRet::ResultStrStr => Type::Result(Box::new(Type::Str), Box::new(Type::Str)),
            RemovedRet::ResultUnitStr => Type::Result(Box::new(Type::Unit), Box::new(Type::Str)),
            RemovedRet::ResultArrayStr => Type::Result(
                Box::new(Type::Array(Box::new(Type::Str))),
                Box::new(Type::Str),
            ),
        }
    }
}

/// Check removed/renamed stdlib APIs. Returns `Some(Type)` when `name` is a
/// removed API (args are still checked so nested errors surface), `None`
/// otherwise.
pub(crate) fn check_call_removed_api(
    checker: &mut Checker,
    name: &str,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
) -> Option<Type> {
    if checker.funcs.contains_key(name) {
        return None;
    }
    let api = REMOVED_APIS.iter().find(|api| api.names.contains(&name))?;
    // Still check the args so nested errors inside them surface, then
    // stop: the name no longer resolves, and letting lookup run on would
    // add a confusing second error.
    for arg in args {
        checker.check_expr(arg);
    }
    for (_, val) in named {
        checker.check_expr(val);
    }
    // Render a successor call hint like `len(b)` from the actual argument
    // expressions. Only renders the arguments when every one is a plain
    // identifier, so the hint never shows a made-up call shape.
    let hint = successor_hint(api.replacement, args);
    let mut diag = DiagKind::DeprecatedApiUsage {
        name: name.to_string(),
        span,
        custom_message: Some(format!("`{name}` is deprecated")),
    }
    .into_raw();
    diag.span = Some(span);
    // Note line (after "="): keep it to the bare successor name, e.g.
    // "`std.bytes.len` is deprecated; use `len` instead".
    diag = diag.with_note(format!(
        "`{name}` is deprecated; use `{}` instead",
        api.replacement
    ));
    // Fix-it / help line: replace the whole call with `len(b)` so both the
    // rendered hint and auto-apply are correct. Span covers the whole call.
    if is_bare_ident(api.replacement) {
        diag = diag.with_fixit(FixIt::safe(span, hint, "replace with successor"));
    }
    checker.errors.push(diag);
    Some(api.ret.to_type(&mut checker.unifier))
}

/// Render a successor call hint like `len(b)` from the successor name and the
/// actual argument expressions. Only renders the arguments when every one is
/// a plain identifier, so the hint never invents a call shape that doesn't
/// match the source (complex expressions fall back to just the name).
fn successor_hint(replacement: &str, args: &[Expr]) -> String {
    if args.is_empty() {
        return replacement.to_string();
    }
    let idents: Vec<&str> = args
        .iter()
        .filter_map(|arg| match arg {
            Expr::Ident { name, .. } => Some(name.as_str()),
            _ => None,
        })
        .collect();
    if idents.len() == args.len() {
        format!("{}({})", replacement, idents.join(", "))
    } else {
        replacement.to_string()
    }
}

/// True when `replacement` is a single bare identifier safe to substitute
/// for the callee (e.g. `len` for `std.bytes.len`), keeping the arguments.
fn is_bare_ident(s: &str) -> bool {
    let mut bytes = s.bytes();
    matches!(bytes.next(), Some(b) if b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Check whether `name` (or its alias-resolved form `resolved`) is a
/// deprecated stdlib API with a successor. Emits Z0031 with an
/// argument-aware fix-it and returns `Some(ret)` if so, `None` otherwise.
///
/// Checked *before* the import gate so a deprecated name reports its
/// successor without requiring `import std.X` first — the user gets a
/// one-step fix (`len(name)`) instead of "add import" then "use len instead".
fn check_call_deprecated(
    checker: &mut Checker,
    name: &str,
    resolved: &str,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
) -> Option<Type> {
    let meta = meta_for(name).or_else(|| meta_for(resolved))?;
    let replaced_by = meta.replaced_by?;
    // Still check the args so nested errors inside them surface, then stop:
    // the name is deprecated and should not be used.
    for arg in args {
        checker.check_expr(arg);
    }
    for (_, val) in named {
        checker.check_expr(val);
    }
    let display = zz_checker_core::canonical_std_name(name).unwrap_or_else(|| name.to_string());
    let hint = successor_hint(replaced_by, args);
    let mut diag = DiagKind::DeprecatedApiUsage {
        name: name.to_string(),
        span,
        custom_message: Some(format!("`{display}` is deprecated")),
    }
    .into_raw();
    diag.span = Some(span);
    diag = diag
        .with_note(format!(
            "`{display}` is deprecated; use `{replaced_by}` instead"
        ))
        .with_fixit(FixIt::safe(span, hint, "replace with successor"));
    checker.errors.push(diag);
    Some(Type::Unit)
}

/// True when `name` is `print` or `println`.
pub(crate) fn is_print_builtin(name: &str) -> bool {
    matches!(name, "print" | "println")
}

/// Handle `print`/`println` builtin calls: variadic, checks each argument,
/// warns about bare function values passed as arguments. Returns `Some(Unit)`
/// if `name` is a print builtin and no local shadows it, `None` otherwise.
pub(crate) fn check_call_print_builtin(
    checker: &mut Checker,
    name: &str,
    args: &[Expr],
    named: &[(Ident, Expr)],
    _span: Span,
    call_node: NodeId,
) -> Option<Type> {
    if !is_print_builtin(name) || checker.local_lookup_opt(name).is_some() {
        return None;
    }
    checker.used_names.insert(name.to_string());
    let key = lookup_std_key(&checker.funcs, name).unwrap_or_else(|| name.to_string());
    let type_args = checker
        .funcs
        .get(&key)
        .map(|sig| vec![Type::Unit; sig.generics.len()])
        .unwrap_or_default();
    checker.record_resolution(
        call_node,
        Resolution::CallTarget {
            target: key,
            type_args,
        },
    );
    for arg in args {
        checker.check_expr(arg);
    }
    for (_, val) in named {
        checker.check_expr(val);
    }
    // A bare function value as any print argument is always a missing
    // `()` (`println(env.os)` would print the function itself instead
    // of calling it). Catch it here with the name attached.
    for arg_expr in args.iter().chain(named.iter().map(|(_, v)| v)) {
        // Resolve silently (lookup_opt, never check_expr: the argument
        // was already checked above and a second pass would duplicate
        // diagnostics).
        let (arg_t, fname) = match arg_expr {
            Expr::Ident { name: n, .. } => (checker.lookup_opt(n), Some(n.clone())),
            Expr::Path { parts, .. } => {
                let joined = parts.join(".");
                (checker.lookup_opt(&joined), Some(joined))
            }
            _ => (None, None),
        };
        let is_func = matches!(
            arg_t.as_ref().map(|t| checker.unifier.resolve(t)),
            Some(Type::Func(_, _))
        ) || matches!(fname.as_deref(), Some(n)
            if zz_checker_core::lookup_std(&checker.funcs, n).is_some()
                && !checker.is_math_const(n));
        if !is_func {
            continue;
        }
        let Some(fname) = fname else { continue };
        let mut diag = DiagKind::CannotPrintFunctionValue {
            span: arg_expr.span(),
            custom_message: Some(format!(
                "cannot print function `{fname}`: call it with arguments"
            )),
        }
        .into_raw();
        diag.span = Some(arg_expr.span());
        diag = diag.with_note(format!("did you mean `{fname}()`?"));
        checker.errors.push(diag);
    }
    // #713: print/println does not take named arguments. ZZ interpolates with
    // `{name}` inside the string instead:
    //   println("{path}\t{size}", path=path, size=size)   // wrong
    //   println("path={path} size={size}")                  // right
    if !named.is_empty() {
        let names: Vec<String> = named.iter().map(|(ident, _)| ident.name.clone()).collect();
        let mut diag = DiagKind::UnknownParameter {
            name: name.to_string(),
            span: named
                .first()
                .map(|(ident, _)| ident.span)
                .unwrap_or(Span::new(0, 0)),
            custom_message: Some(format!(
                "`{name}` does not take named arguments; interpolate with `{{name}}` instead",
                name = name
            )),
        }
        .into_raw();
        diag.span = Some(
            named
                .first()
                .map(|(ident, _)| ident.span)
                .unwrap_or(Span::new(0, 0)),
        );
        diag = diag.with_note(format!(
            "use `{}={{{}}}` inside the string, e.g. `println(\"{}\")`",
            names.join(", "),
            names[0],
            names
                .iter()
                .map(|n| format!("{n}={{{n}}}"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
        checker.errors.push(diag);
    }
    Some(Type::Unit)
}

/// Report an ambiguous trait-bound method call (`T: A + B` where both traits
/// declare `method`). Returns `true` when an error was reported, so the caller
/// can stop resolving — there is no single dispatch slot to fill.
fn report_ambiguous_trait_method(
    checker: &mut Checker,
    recv_t: &Type,
    method: &str,
    span: Span,
) -> bool {
    let Type::Named(gen) = recv_t else {
        return false;
    };
    let mut providers: Vec<String> = Vec::new();
    for bound in checker.current_bounds.get(gen).into_iter().flatten() {
        let zz_span_ast::ast::TraitBound::User(tname, _) = bound else {
            continue;
        };
        if checker
            .traits
            .get(tname)
            .is_some_and(|t| t.methods.contains_key(method))
            && !providers.contains(tname)
        {
            providers.push(tname.clone());
        }
    }
    if providers.len() <= 1 {
        return false;
    }
    let mut diag = DiagKind::UnknownMethod {
        method: method.to_string(),
        on_type: gen.to_string(),
        span,
        custom_message: Some(format!(
            "method `{method}` is ambiguous for type parameter `{gen}`: provided by `{}` and `{}`",
            providers[0], providers[1]
        )),
    }
    .into_raw();
    diag.span = Some(span);
    checker.errors.push(diag);
    true
}

/// Type-check a call expression and record its resolution under `node_id`.
pub(crate) fn check_call_expr(
    checker: &mut Checker,
    callee: &Expr,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
    call_node: NodeId,
) -> Type {
    let callee = check_call_resolve_alias(checker, callee);
    // Direct call of a named function: bypass `lookup` so generic
    // functions are instantiated here rather than rejected as values.
    let direct_name = match &callee {
        Expr::Ident { name, .. } => Some(name.clone()),
        Expr::Path { parts, .. } => Some(parts.join(".")),
        Expr::Field { obj, name, .. } => {
            match check_call_field_callee(checker, obj, name.clone(), args, named, span, call_node)
            {
                Some(t) => return t,
                None => {
                    // Try alias-qualified direct name: `f.write` → `std.fs.write`
                    if let Expr::Ident { name: obj_name, .. } = &**obj {
                        Some(format!("{obj_name}.{name}"))
                    } else {
                        None
                    }
                }
            }
        }
        _ => None,
    };
    if let Some(t) =
        check_call_direct_name(checker, &direct_name, &callee, args, named, span, call_node)
    {
        return t;
    }
    if let Some(t) = check_call_path_method(checker, &callee, args, named, span, call_node) {
        return t;
    }
    check_call_callee_type(checker, &callee, args, named, span, call_node)
}

/// Look up a stdlib namespace method and return the actual key matched plus
/// its signature.
fn lookup_ns_method(checker: &Checker, ns: &str, method: &str) -> Option<(String, FuncSig)> {
    let cand = format!("{ns}.{method}");
    let key = lookup_std_key(&checker.funcs, &cand)?;
    checker.funcs.get(&key).cloned().map(|sig| (key, sig))
}

/// Resolve a method signature for a typed receiver, returning the actual key
/// in `checker.funcs`, the signature, and the trait name for bound-derived
/// generic methods.
pub(crate) fn lookup_method_sig(
    checker: &Checker,
    recv_t: &Type,
    method: &str,
) -> Option<(String, FuncSig, Option<String>)> {
    let ns =
        |name: &str| lookup_ns_method(checker, name, method).map(|(key, sig)| (key, sig, None));
    match recv_t {
        Type::Named(gen) => {
            let mut found = None;
            for bound in checker.current_bounds.get(gen).into_iter().flatten() {
                let zz_span_ast::ast::TraitBound::User(tname, _) = bound else {
                    continue;
                };
                let Some(msig) = checker
                    .traits
                    .get(tname)
                    .and_then(|t| t.methods.get(method))
                else {
                    continue;
                };
                if found.is_some() {
                    continue;
                }
                let mut subs = std::collections::HashMap::new();
                subs.insert(
                    zz_checker_core::SELF_TYPE_PARAM.to_string(),
                    Type::Named(gen.clone()),
                );
                let mut sig = msig.clone();
                for (_, ty) in sig.params.iter_mut() {
                    *ty = zz_infer::subst(ty, &subs);
                }
                sig.ret = zz_infer::subst(&sig.ret, &subs);
                found = Some((format!("{tname}.{method}"), sig, Some(tname.clone())));
            }
            found
        }
        Type::Str => ns("str"),
        Type::Array(_) => ns("vec"),
        Type::Bytes => ns("bytes"),
        Type::Option(_) => ns("option"),
        Type::Result(_, _) => ns("result"),
        Type::Int => ns("int"),
        Type::Float => ns("float"),
        Type::Bool => ns("bool"),
        Type::Response | Type::HttpRequest | Type::HttpServer => ns("http"),
        Type::TcpStream | Type::TcpListener => ns("net"),
        Type::Json => ns("json"),
        Type::Db => ns("sqlz"),
        Type::Chan => ns("chan"),
        Type::TaskJoin => ns("task"),
        Type::Opaque(tag) => ns(tag),
        Type::Struct(sname, _) | Type::Enum(sname, _) => {
            if let Some(key) = lookup_std_key(&checker.funcs, &format!("{sname}.{method}")) {
                return checker.funcs.get(&key).cloned().map(|sig| (key, sig, None));
            }
            let (ns_name, _) = sname.rsplit_once('.')?;
            ns(ns_name)
        }
        _ => None,
    }
}

fn record_call_resolution(
    checker: &mut Checker,
    call_node: NodeId,
    target: &str,
    sig: &FuncSig,
    subs: &std::collections::HashMap<String, Type>,
) {
    if call_node.0 == 0 {
        return;
    }
    let type_args = sig
        .generics
        .iter()
        .map(|g| subs.get(g).cloned().unwrap_or(Type::Unit))
        .collect();
    checker.record_resolution(
        call_node,
        Resolution::CallTarget {
            target: target.to_string(),
            type_args,
        },
    );
}

/// Handle a `Field` callee (`obj.method(...)`): type-check the receiver,
/// resolve the method signature against the receiver's type (builtins,
/// struct/enum impls, embedded promotion), lint HTTP route/param usage,
/// and delegate to `check_method_call`. Returns `Some(type)` if a method
/// was dispatched, `None` to fall through to direct-name handling.
pub(crate) fn check_call_field_callee(
    checker: &mut Checker,
    obj: &Expr,
    method: String,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
    call_node: NodeId,
) -> Option<Type> {
    // Namespace-qualified field call like `f.write()` where `f` is an
    // import alias head (`import std.fs as f`): don't resolve `f` as a
    // value — it's a module alias. Return None so direct_name resolution
    // can rewrite `f.write` → `std.fs.write` via alias resolution.
    if let Expr::Ident { name: obj_name, .. } = obj {
        if checker.module_aliases.contains_key(obj_name)
            || checker.import_aliases.contains_key(obj_name)
        {
            return None;
        }
    }
    let recv_t = checker.check_expr(obj);
    let recv_t = checker.unifier.resolve(&recv_t);
    // Two trait bounds that both declare `method` make the call ambiguous:
    // there is exactly one dispatch slot, and picking a bound silently would
    // make the meaning depend on declaration order.
    if report_ambiguous_trait_method(checker, &recv_t, &method, span) {
        return Some(Type::Error);
    }
    // Phase 2.2: `std.http` route + param lint on typed receivers.
    if matches!(checker.unifier.resolve(&recv_t), Type::HttpServer) && is_route_method(&method) {
        let root = match obj {
            Expr::Ident { name, .. } => Some(name.clone()),
            _ => None,
        };
        checker.lint_http_route_method(root, &method, args, span);
    } else if method == "param" && matches!(checker.unifier.resolve(&recv_t), Type::HttpRequest) {
        // Field-call args exclude the receiver: `req.param(name)`.
        checker.lint_http_param(args.first());
    }
    // Dot-call order for a `Field` callee (`makePoint().get()`):
    // the receiver's own `impl` method (`{Type}.{method}`) wins
    // over a same-named receiver-implicit free function (#500).
    // The free signature is restored below when nothing matches,
    // so its mismatch diagnostics are unchanged.
    let impl_owned = checker.receiver_impl_method(&recv_t, &method);
    if impl_owned {
        if let Type::Struct(name, _) | Type::Enum(name, _) = checker.unifier.resolve(&recv_t) {
            // Mark the called impl method as used so the unused-impl-method
            // warning stays silent for called methods (covers struct and enum
            // receivers alike).
            checker
                .used_impl_methods
                .insert((name.clone(), method.clone()), span);
        }
    }
    let free_key = lookup_std_key(&checker.funcs, &method);
    let free_sig = free_key
        .as_ref()
        .and_then(|key| checker.funcs.get(key).cloned());
    let mut target: Option<String> = if impl_owned { None } else { free_key.clone() };
    let mut trait_id: Option<String> = None;
    let mut sig = if impl_owned { None } else { free_sig.clone() };
    if sig.is_none() {
        if let Some((key, msig, tid)) = lookup_method_sig(checker, &recv_t, &method) {
            target = Some(key);
            trait_id = tid;
            sig = Some(msig);
        }
    }
    // Embedded promotion: `u.area()` dispatches to `Base.area`
    // when `User` embeds `Base`. The runtime passes the embedded
    // value as the receiver, so the outer type is not unified
    // against the method's receiver below.
    let mut promoted_recv: Option<Type> = None;
    if sig.is_none() {
        if let Type::Struct(sname, sargs) = checker.unifier.resolve(&recv_t) {
            if let Some((defining, psig)) = checker.find_struct_method(&sname, &method) {
                promoted_recv = checker
                    .promoted_method_receiver(&sname, &sargs, &defining)
                    .or_else(|| Some(Type::Struct(defining.clone(), Vec::new())));
                target = Some(format!("{defining}.{method}"));
                sig = Some(psig);
            }
        }
    }
    // No method matched: restore the free signature so the call
    // reports a mismatch against it rather than falling through.
    if sig.is_none() {
        sig = free_sig;
    }
    // Populate impl_id from the impl registry so downstream consumers
    // (codegen) can emit `<Type as Trait>::method` instead of just
    // `Type.method`. Look up which trait impl provides this method for the
    // receiver's concrete type. Coherence guarantees at most one impl per
    // (trait, type); if several traits provide the method we leave impl_id
    // None (ambiguity is surfaced at the call site elsewhere).
    let mut impl_id: Option<String> = None;
    if sig.is_some() {
        if let Some(type_key) = trait_type_key(&recv_t) {
            let matches: Vec<String> = checker
                .impl_table
                .iter()
                .filter(|((_, key), entry)| key == &type_key && entry.methods.contains_key(&method))
                .map(|((trait_key, _), _)| trait_key.clone())
                .collect();
            if matches.len() == 1 {
                impl_id = Some(matches[0].clone());
            }
        }
    }
    sig.map(|sig| {
        checker.check_method_call(&crate::MethodCall {
            sig: &sig,
            recv_t: &recv_t,
            promoted_recv,
            method: &method,
            args,
            named,
            span,
            node_id: call_node,
            target: target.as_deref(),
            trait_id: trait_id.as_deref(),
            impl_id: impl_id.as_deref(),
        })
    })
}

/// Check `sqlz.query` / `sqlz.exec` / `sqlz.transaction` / `pg.*` / `mysql.*`
/// direct-name calls. Returns `Some(Type)` when handled, `None` otherwise.
pub(crate) fn check_call_sqlz(
    checker: &mut Checker,
    name: &str,
    callee: &Expr,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
    call_node: NodeId,
) -> Option<Type> {
    let is_pg_call = name == "pg.query"
        || name == "pg.exec"
        || name == "postgres.query"
        || name == "postgres.exec"
        || name == "std.sqlz.postgres.query"
        || name == "std.sqlz.postgres.exec"
        || name == "my.query"
        || name == "my.exec"
        || name == "mysql.query"
        || name == "mysql.exec"
        || name == "std.sqlz.mysql.query"
        || name == "std.sqlz.mysql.exec";
    if !name.starts_with("sqlz") && !name.starts_with("std.sqlz") && !is_pg_call {
        return None;
    }
    let sig = zz_checker_core::lookup_std(&checker.funcs, name).cloned()?;
    // Only take this path when the leading component really
    // is the module namespace (NOT a local variable).
    let recv_is_module = match callee {
        Expr::Path { parts, .. } => parts.len() >= 2 && checker.lookup_opt(&parts[0]).is_none(),
        _ => false,
    };
    if !recv_is_module {
        return None;
    }
    checker.used_names.insert(name.to_string());
    let (ps, ret, subs) = checker.instantiate(&sig);
    let pnames: Vec<String> = sig.params.iter().map(|(n, _)| n.clone()).collect();
    checker.check_args_against(
        Some(short_name(name)),
        &pnames,
        &ps,
        &sig.has_default,
        args,
        named,
        span,
    );
    let key = lookup_std_key(&checker.funcs, name).unwrap_or_else(|| name.to_string());
    record_call_resolution(checker, call_node, &key, &sig, &subs);
    // Explicit-receiver forms (`pg.query(db, sql)`,
    // `sqlz.query(db, sql)`) carry the SQL second;
    // the bare method-namespace form carries it first.
    // Skip for transaction — second arg is a closure, not SQL.
    let is_tx_call = name == "sqlz.transaction" || name == "std.sqlz.transaction";
    if !is_tx_call {
        let sql_idx = if is_pg_call || args.len() >= 2 { 1 } else { 0 };
        if let Some(sql_arg) = args.get(sql_idx) {
            checker.verify_sql_params(sql_arg, span);
        }
    }
    checker.defer_bounds(&sig, &subs, span);
    Some(ret)
}

/// Short display name for call diagnostics: `math.sin` → `sin`.
fn short_name(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

#[allow(clippy::too_many_arguments)]
/// Check `input` / `range` builtins. Returns `Some(Type)` when handled, `None` otherwise.
pub(crate) fn check_call_input_range(
    checker: &mut Checker,
    name: &str,
    args: &[Expr],
    named: &[(Ident, Expr)],
    sig: &zz_checker_core::FuncSig,
    ret: Type,
    subs: &std::collections::HashMap<String, Type>,
    span: Span,
) -> Option<Type> {
    if name != "input" && name != "range" {
        return None;
    }
    checker.used_names.insert(name.to_string());
    if name == "input" {
        if args.len() + named.len() > 1 {
            let mut diag = DiagKind::CallArity {
                expected: 1,
                found: args.len() + named.len(),
                span,
                custom_message: Some(format!(
                    "expected 0 or 1 arguments, found {}",
                    args.len() + named.len()
                )),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
        } else if args.len() + named.len() == 0 {
            let mut diag = DiagKind::CallArity {
                expected: 1,
                found: 0,
                span,
                custom_message: Some("expected 1 argument, found 0".to_string()),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
        } else if args.len() + named.len() == 1 {
            let arg_expr = if !args.is_empty() {
                &args[0]
            } else {
                &named[0].1
            };
            let at = checker.check_expr(arg_expr);
            if let Err(e) = checker.unifier.unify(&at, &Type::Str) {
                checker.report_mismatch(e, arg_expr.span());
            }
        }
    }
    if name == "range" {
        let total = args.len() + named.len();
        if total == 0 || total > 3 {
            let mut diag = DiagKind::CallArity {
                expected: 3,
                found: total,
                span,
                custom_message: Some(format!("range expects 1, 2, or 3 arguments, found {total}")),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
        } else {
            for arg in args {
                let at = checker.check_expr(arg);
                if let Err(e) = checker.unifier.unify(&at, &Type::Int) {
                    checker.report_mismatch(e, arg.span());
                }
            }
            for (_, val) in named {
                let at = checker.check_expr(val);
                if let Err(e) = checker.unifier.unify(&at, &Type::Int) {
                    checker.report_mismatch(e, val.span());
                }
            }
        }
    }
    checker.defer_bounds(sig, subs, span);
    Some(ret)
}

/// Smart suggestion for unknown qualified function calls with a one-edit
/// fixit when unambiguous. Returns `Some(Type::Unit)` when a suggestion was
/// reported, `None` otherwise.
/// A candidate function for suggestion scoring, cloned from `checker.funcs`
/// so we can borrow `checker` mutably for type-checking call arguments.
#[derive(Clone)]
struct SuggestionCandidate {
    name: String,
    params: Vec<(String, Type)>,
}

pub(crate) fn check_call_unknown_suggestion(
    checker: &mut Checker,
    name: &str,
    callee: &Expr,
    args: &[Expr],
    span: Span,
) -> Option<Type> {
    let head = name.split('.').next().unwrap_or(name);
    let head_is_local = checker.env.iter().rev().any(|s| s.contains_key(head));
    // Function-name typo suggestions apply to unqualified user functions and
    // fully-qualified `std.*` names. Other dotted paths (`math.sin`,
    // `fs.remve`, `Enum.Variant`, `value.method`) belong to the scope's
    // import/namespace logic or the type-directed call paths, which have
    // their own diagnostics.
    let is_other_qualified = name.contains('.') && !name.starts_with("std.");
    if checker.funcs.contains_key(name)
        || !matches!(callee, Expr::Path { .. } | Expr::Ident { .. })
        || head_is_local
        || is_other_qualified
    {
        return None;
    }
    // Phase 1: Collect candidate names and their signatures (cloned so we
    // can borrow checker mutably for type-checking args below).
    let candidates: Vec<SuggestionCandidate> = checker
        .funcs
        .iter()
        .flat_map(|(k, sig)| {
            let mut v = vec![SuggestionCandidate {
                name: k.clone(),
                params: sig.params.clone(),
            }];
            if let Some(bare) = k.rsplit('.').next() {
                if bare != k {
                    v.push(SuggestionCandidate {
                        name: bare.to_string(),
                        params: sig.params.clone(),
                    });
                }
            }
            v
        })
        .collect();
    // A bare name that is itself a std alias (e.g. `sin` from
    // `std.math.sin`) is an unimported std function: let the scope suggest
    // the import instead of renaming the call to itself.
    if candidates.iter().any(|c| c.name == name) {
        return None;
    }
    // Phase 2: Type-check arguments (borrows checker mutably). Since no
    // function was found, this is the first/only time the args are checked.
    let arg_types: Vec<Type> = args.iter().map(|arg| checker.check_expr(arg)).collect();
    // Phase 3: Resolve arg types and compute signature-fit scores.
    let resolved_arg_types: Vec<Type> = arg_types
        .iter()
        .map(|t| checker.unifier.resolve(t).clone())
        .collect();
    let candidate_names: Vec<&str> = candidates.iter().map(|c| c.name.as_str()).collect();
    let mut fit_scores: Vec<u32> = Vec::with_capacity(candidates.len());
    for candidate in &candidates {
        let n_params = candidate.params.len();
        let n_args = resolved_arg_types.len();
        let type_matches: Vec<bool> = candidate
            .params
            .iter()
            .zip(resolved_arg_types.iter())
            .map(|((_, param_ty), arg_ty)| param_ty == arg_ty)
            .collect();
        // Return-type context is unknown at this point; assume it fits
        // (cost 0). A future enhancement could check the expected return type.
        let score = signature_fit_for(n_params, n_args, &type_matches, true);
        fit_scores.push(score);
    }
    let signals = RankSignals {
        signature_fit: Some(&fit_scores),
        imported_modules: &[],
    };
    let ranked = suggest_ranked(name, &candidate_names, Some(&signals));
    // Confident matches share a leading character and are within the max
    // edit distance; cap at three for display.
    let top: Vec<&str> = ranked
        .iter()
        .filter(|s| common_prefix_len_ci(name, s.candidate) >= 1)
        .take(3)
        .map(|s| s.candidate)
        .collect();
    if top.is_empty() {
        return None;
    }
    let callee_span = match callee {
        Expr::Path { span, .. } | Expr::Ident { span, .. } => *span,
        _ => span,
    };
    let desc = |cand: &str| -> String {
        zz_checker_core::meta_for(cand)
            .and_then(|m| m.description)
            .unwrap_or("")
            .to_string()
    };
    match top.len() {
        1 => {
            let desc = desc(top[0]);
            let note = if desc.is_empty() {
                format!("did you mean `{}`?", top[0])
            } else {
                format!("did you mean `{}`? — {desc}", top[0])
            };
            let mut diag = DiagKind::UnknownFunction {
                name: name.to_string(),
                span: callee_span,
                custom_message: None,
            }
            .into_raw();
            diag.span = Some(callee_span);
            diag = diag.with_note(note).with_fixit(FixIt::safe(
                callee_span,
                top[0].to_string(),
                "replace with suggested function",
            ));
            checker.errors.push(diag);
        }
        _ => {
            let alternatives: Vec<String> = top.iter().map(|s| s.to_string()).collect();
            let desc = desc(top[0]);
            let note = if desc.is_empty() {
                format!("did you mean `{}`?", top[0])
            } else {
                format!("did you mean `{}`? — {desc}", top[0])
            };
            let alt_list = alternatives.join("`, `");
            let mut diag = DiagKind::UnknownFunction {
                name: name.to_string(),
                span: callee_span,
                custom_message: None,
            }
            .into_raw();
            diag.span = Some(callee_span);
            diag = diag
                .with_note(format!("{note} (`{alt_list}`)"))
                .with_fixit(FixIt::ambiguous(
                    callee_span,
                    top[0].to_string(),
                    "replace with suggested function",
                    alternatives,
                ));
            checker.errors.push(diag);
        }
    }
    Some(Type::Unit)
}

pub(crate) fn check_call_path_method(
    checker: &mut Checker,
    callee: &Expr,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
    call_node: NodeId,
) -> Option<Type> {
    let Expr::Path {
        parts,
        span: pspan,
        node_id: _,
    } = callee
    else {
        return None;
    };
    if parts.len() < 2 {
        return None;
    }
    // If the path head is a module alias (e.g. `f` in `import std.fs as f`),
    // don't resolve it as a value — alias-qualified calls like `f.write()`
    // are handled by check_call_direct_name or check_call_callee_type via
    // alias resolution.
    if checker.module_aliases.contains_key(&parts[0])
        || checker.import_aliases.contains_key(&parts[0])
    {
        return None;
    }
    let joined = parts.join(".");
    if let Some(t) = check_call_path_enum_construction(checker, parts, args, named, span, call_node)
    {
        return Some(t);
    }
    if parts.len() >= 3 {
        if let Some(t) =
            check_call_path_variant_method(checker, parts, args, named, *pspan, span, call_node)
        {
            return Some(t);
        }
    }
    if let Some(t) = check_call_path_local_var(checker, callee, &joined, args, named, span) {
        return Some(t);
    }
    let method = parts.last().unwrap();
    let recv_t = checker.lookup_path(&parts[..parts.len() - 1], *pspan);
    if let Some(t) = check_call_path_type_dispatch(
        checker, &recv_t, method, args, named, *pspan, span, call_node,
    ) {
        return Some(t);
    }
    None
}

/// Enum construction for a path callee: `Token.IntLit(1)` builds a value,
/// not a function invocation. Returns `Some(Type)` when handled, `None`
/// when it is not an enum construction or the name resolves to a value.
fn check_call_path_enum_construction(
    checker: &mut Checker,
    parts: &[String],
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
    call_node: NodeId,
) -> Option<Type> {
    let enum_head = parts[..parts.len() - 1].join(".");
    let canonical_head = checker.canonical_enum_name(&enum_head);
    if !checker.enums.contains_key(&canonical_head)
        || checker.funcs.contains_key(&parts.join("."))
        || checker.lookup_opt(&enum_head).is_some()
    {
        return None;
    }
    let variant = parts.last().cloned().unwrap_or_default();
    if let Some(index) = checker
        .enums
        .get(&canonical_head)
        .and_then(|sig| sig.variants.iter().position(|(v, _)| v == &variant))
    {
        checker.record_resolution(
            call_node,
            Resolution::VariantId {
                enum_name: canonical_head.clone(),
                variant: variant.clone(),
                index,
            },
        );
    }
    checker.check_enum_construction(&canonical_head, &variant, args, named, span)
}

/// Method call on a constructed variant: `Token.IntLit(1).add(2)` — the
/// first arg fills the payload, the rest go to the method.
fn check_call_path_variant_method(
    checker: &mut Checker,
    parts: &[String],
    args: &[Expr],
    named: &[(Ident, Expr)],
    pspan: Span,
    span: Span,
    call_node: NodeId,
) -> Option<Type> {
    let enum_head = parts[..parts.len() - 2].join(".");
    let canonical_head = checker.canonical_enum_name(&enum_head);
    if !checker.enums.contains_key(&canonical_head)
        || checker.funcs.contains_key(&parts.join("."))
        || checker.lookup_opt(&enum_head).is_some()
    {
        return None;
    }
    let variant = parts[parts.len() - 2].clone();
    let method = parts.last().cloned().unwrap_or_default();
    let _pv = checker.enum_variant_payload(&canonical_head, &variant, pspan);
    match _pv {
        Some(Some(pty)) => check_call_path_variant_payload(
            checker,
            &canonical_head,
            &variant,
            &method,
            pty,
            args,
            named,
            span,
            call_node,
        ),
        Some(None) => {
            let recv = Expr::Path {
                parts: parts[..parts.len() - 1].to_vec(),
                span: pspan,
                node_id: NodeId::default(),
            };
            let field_callee = Expr::Field {
                obj: Box::new(recv),
                name: parts.last().cloned().unwrap_or_default(),
                span: pspan,
                node_id: NodeId::default(),
            };
            Some(checker.check_call(&field_callee, args, named, span, call_node))
        }
        None => {
            let (gen_vars, _) = checker.fresh_enum_vars(&canonical_head);
            Some(Type::Enum(canonical_head.to_string(), gen_vars))
        }
    }
}

/// Variant method with a payload: first arg fills the payload, rest go to
/// the method.
#[allow(clippy::too_many_arguments)]
fn check_call_path_variant_payload(
    checker: &mut Checker,
    canonical_head: &str,
    variant: &str,
    method: &str,
    pty: Type,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
    call_node: NodeId,
) -> Option<Type> {
    if args.is_empty() {
        let mut diag = DiagKind::EnumVariantHoldsAValue {
            variant: format!("{canonical_head}.{variant}"),
            span,
            custom_message: Some(format!(
                "variant `{canonical_head}.{variant}` holds a value: pass it before the method arguments (e.g. `{canonical_head}.{variant}(v).{method}(...)`)"
            )),
        }
        .into_raw();
        diag.span = Some(span);
        checker.errors.push(diag);
        return None;
    }
    let (gen_vars, gen_map) = checker.fresh_enum_vars(canonical_head);
    let at = checker.check_expr(&args[0]);
    let exp = infer_subst(&pty, &gen_map);
    if let Err(e) = checker.unifier.unify(&at, &exp) {
        checker.report_mismatch(e, args[0].span());
    }
    let recv_args: Vec<Type> = gen_vars
        .iter()
        .map(|v| checker.unifier.resolve_deep(v))
        .collect();
    let recv_t = Type::Enum(canonical_head.to_string(), recv_args);
    let mut target: Option<String> = None;
    let mut sig = checker
        .funcs
        .get(&format!("{canonical_head}.{method}"))
        .cloned();
    if sig.is_some() {
        target = Some(format!("{canonical_head}.{method}"));
    }
    if sig.is_none() {
        if let Some((ns, _)) = canonical_head.rsplit_once('.') {
            if let Some((key, found)) = lookup_ns_method(checker, ns, method) {
                target = Some(key);
                sig = Some(found);
            }
        }
    }
    if let Some(sig) = sig {
        checker
            .used_names
            .insert(format!("{canonical_head}.{method}"));
        return Some(checker.check_method_call(&crate::MethodCall {
            sig: &sig,
            recv_t: &recv_t,
            promoted_recv: None,
            method,
            args: &args[1..],
            named,
            span,
            node_id: call_node,
            target: target.as_deref(),
            trait_id: None,
            impl_id: None,
        }));
    }
    let mut diag = DiagKind::UnknownMethod {
        method: method.to_string(),
        on_type: canonical_head.to_string(),
        span,
        custom_message: Some(format!(
            "unknown method `{method}` for enum `{canonical_head}`"
        )),
    }
    .into_raw();
    diag.span = Some(span);
    checker.errors.push(diag);
    let (gen_vars, _) = checker.fresh_enum_vars(canonical_head);
    Some(Type::Enum(canonical_head.to_string(), gen_vars))
}

/// Method call on a genuine local variable value: `db.exec(...)` on a
/// local `db`, never the seeded free function.
fn check_call_path_local_var(
    checker: &mut Checker,
    callee: &Expr,
    joined: &str,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
) -> Option<Type> {
    if checker.method_shadow_call(callee, args, named) {
        return None;
    }
    let var_ty = checker.lookup_opt(joined)?;
    let callee_t = checker.unifier.resolve(&var_ty);
    match &callee_t {
        Type::Func(..) | Type::Named(..) => {
            let pnames: Vec<String> = (0..args.len()).map(|i| format!("_{i}")).collect();
            match callee_t {
                Type::Func(ps, ret) => {
                    checker.check_args_against(None, &pnames, &ps, &[], args, named, span);
                    return Some(*ret);
                }
                Type::Named(ref nname) => {
                    if let Some(sig) = zz_checker_core::lookup_std(&checker.funcs, nname).cloned() {
                        let (ps, ret, subs) = checker.instantiate(&sig);
                        let pnames: Vec<String> =
                            sig.params.iter().map(|(n, _)| n.clone()).collect();
                        checker.check_args_against(
                            Some(short_name(nname)),
                            &pnames,
                            &ps,
                            &sig.has_default,
                            args,
                            named,
                            span,
                        );
                        checker.defer_bounds(&sig, &subs, span);
                        return Some(ret);
                    }
                }
                _ => {}
            }
            None
        }
        Type::Var(_) => {
            let arg_types: Vec<Type> = args.iter().map(|a| checker.check_expr(a)).collect();
            let ret_var = checker.unifier.fresh_var_at(span, "call return");
            let func_ty = Type::Func(arg_types, Box::new(ret_var.clone()));
            if let Err(e) = checker.unifier.unify(&var_ty, &func_ty) {
                checker.report_mismatch(e, span);
            }
            Some(checker.unifier.resolve(&ret_var))
        }
        _ => None,
    }
}

/// Type-based stdlib dispatch for `recv.method(...)` on a path callee.
#[allow(clippy::too_many_arguments)]
fn check_call_path_type_dispatch(
    checker: &mut Checker,
    recv_t: &Type,
    method: &str,
    args: &[Expr],
    named: &[(Ident, Expr)],
    pspan: Span,
    span: Span,
    call_node: NodeId,
) -> Option<Type> {
    let recv_t_resolved = checker.unifier.resolve(recv_t);
    // `s.draw()` parses as a path callee, so the generic-receiver case is
    // resolved here too: a `T: Draw` bound is the only thing that makes the
    // call legal, and it must report the same ambiguity as the field form.
    if report_ambiguous_trait_method(checker, &recv_t_resolved, method, span) {
        return Some(Type::Error);
    }
    let impl_owned = checker.receiver_impl_method(&recv_t_resolved, method);
    if impl_owned {
        if let Type::Struct(name, _) | Type::Enum(name, _) = &recv_t_resolved {
            // Mark the called impl method as used so the unused-impl-method
            // warning stays silent for called methods (covers struct and enum
            // receivers alike).
            checker
                .used_impl_methods
                .insert((name.clone(), method.to_string()), span);
        }
    }
    let free_key = lookup_std_key(&checker.funcs, method);
    let free_sig = free_key
        .as_ref()
        .and_then(|key| checker.funcs.get(key).cloned());
    let mut target: Option<String> = if impl_owned { None } else { free_key.clone() };
    let mut trait_id: Option<String> = None;
    let mut sig = if impl_owned { None } else { free_sig.clone() };
    if sig.is_none() {
        if let Some((key, found, tid)) = lookup_method_sig(checker, &recv_t_resolved, method) {
            target = Some(key);
            trait_id = tid;
            sig = Some(found);
        }
    }
    // Embedded promotion.
    let mut promoted_recv: Option<Type> = None;
    if sig.is_none() {
        if let Type::Struct(sname, sargs) = checker.unifier.resolve(recv_t) {
            if let Some((defining, psig)) = checker.find_struct_method(&sname, method) {
                promoted_recv = checker
                    .promoted_method_receiver(&sname, &sargs, &defining)
                    .or_else(|| Some(Type::Struct(defining.clone(), Vec::new())));
                target = Some(format!("{defining}.{method}"));
                sig = Some(psig);
            }
        }
    }
    if sig.is_none() {
        sig = free_sig;
    }
    let sig = sig?;
    // sqlz method form.
    if (method == "query" || method == "exec" || method == "transaction")
        && matches!(checker.unifier.resolve(recv_t), Type::Db)
    {
        if let Some(target) = target {
            if call_node.0 != 0 {
                checker.record_resolution(
                    call_node,
                    Resolution::MethodTarget {
                        target,
                        trait_id,
                        impl_id: None,
                        type_args: Vec::new(),
                    },
                );
            }
        }
        return check_call_path_sqlz_method(
            checker, &sig, recv_t, method, args, named, pspan, span,
        );
    }
    // Generic method dispatch.
    let (ps, ret, subs) = checker.instantiate(&sig);
    if ps.is_empty() {
        let mut diag = DiagKind::MethodTakesNoArguments {
            method: method.to_string(),
            span,
            custom_message: None,
        }
        .into_raw();
        diag.span = Some(span);
        checker.errors.push(diag);
        return Some(Type::Unit);
    }
    if let Some(promoted) = promoted_recv {
        if let Err(e) = checker.unifier.unify(&promoted, &ps[0]) {
            checker.report_mismatch(e, pspan);
        }
    } else if let Err(e) = checker.unifier.unify(recv_t, &ps[0]) {
        checker.report_mismatch(e, pspan);
    }
    checker.check_args_against(
        None,
        &sig.params[1..]
            .iter()
            .map(|(n, _)| n.clone())
            .collect::<Vec<_>>(),
        &ps[1..],
        &[],
        args,
        named,
        span,
    );
    checker.defer_bounds(&sig, &subs, span);
    if let Some(target) = target {
        if call_node.0 != 0 {
            let type_args = sig
                .generics
                .iter()
                .map(|g| subs.get(g).cloned().unwrap_or(Type::Unit))
                .collect();
            checker.record_resolution(
                call_node,
                Resolution::MethodTarget {
                    target,
                    trait_id,
                    impl_id: None,
                    type_args,
                },
            );
        }
    }
    Some(ret)
}

/// sqlz method form: `db.exec(sql)`, `db.query(sql)`,
/// `db.transaction(fn(tx) { ... })` — receiver is implicit.
#[allow(clippy::too_many_arguments)]
fn check_call_path_sqlz_method(
    checker: &mut Checker,
    sig: &zz_checker_core::FuncSig,
    recv_t: &Type,
    method: &str,
    args: &[Expr],
    named: &[(Ident, Expr)],
    pspan: Span,
    span: Span,
) -> Option<Type> {
    let (ps, ret, subs) = checker.instantiate(sig);
    if !ps.is_empty() {
        if let Err(e) = checker.unifier.unify(recv_t, &ps[0]) {
            checker.report_mismatch(e, pspan);
        }
    }
    let expected = ps.len().saturating_sub(1);
    let actual = args.len() + named.len();
    if actual != expected {
        let mut diag = DiagKind::CallArity {
            expected,
            found: actual,
            span,
            custom_message: Some(format!("expected {expected} argument(s), found {actual}")),
        }
        .into_raw();
        diag.span = Some(span);
        checker.errors.push(diag);
    } else if expected >= 1 {
        for (i, arg) in args.iter().enumerate() {
            if ps.len() >= 2 + i {
                if let Expr::Closure {
                    params,
                    ret_ty,
                    body,
                    span: cspan,
                    node_id: _,
                } = arg
                {
                    let expected_t = checker.unifier.resolve(&ps[1 + i]);
                    let ep = if let Type::Func(ep, _) = &expected_t {
                        Some(ep.as_slice())
                    } else {
                        None
                    };
                    let at = checker.check_closure(params, ret_ty.as_ref(), body, *cspan, ep);
                    if let Err(e) = checker.unifier.unify(&at, &ps[1 + i]) {
                        checker.report_mismatch(e, arg.span());
                    } else {
                        if let Some((member, expected)) =
                            find_union_violation(checker, &at, &ps[1 + i])
                        {
                            let at_r = checker.unifier.resolve_deep(&at);
                            let pt_r = checker.unifier.resolve_deep(&ps[1 + i]);
                            let mut notes = Vec::new();
                            notes.push(format!(
                                "argument element `{member}` does not fit expected type `{expected}`"
                            ));
                            notes.push(format!(
                                "to fix: convert `{member}` to `{expected}`, or change the parameter type to `{at_r}`"
                            ));
                            let e = UnifyError {
                                message: "type mismatch".into(),
                                left: at_r.to_string(),
                                right: pt_r.to_string(),
                                context: None,
                                left_span: None,
                                right_span: None,
                                left_ty: Box::new(at_r),
                                right_ty: Box::new(pt_r),
                            };
                            checker.report_mismatch_with_notes(e, arg.span(), notes);
                        }
                    }
                } else {
                    let at = checker.check_expr(arg);
                    if let Err(e) = checker.unifier.unify(&at, &ps[1 + i]) {
                        checker.report_mismatch(e, arg.span());
                    } else {
                        if let Some((member, expected)) =
                            find_union_violation(checker, &at, &ps[1 + i])
                        {
                            let at_r = checker.unifier.resolve_deep(&at);
                            let pt_r = checker.unifier.resolve_deep(&ps[1 + i]);
                            let mut notes = Vec::new();
                            notes.push(format!(
                                "argument element `{member}` does not fit expected type `{expected}`"
                            ));
                            notes.push(format!(
                                "to fix: convert `{member}` to `{expected}`, or change the parameter type to `{at_r}`"
                            ));
                            let e = UnifyError {
                                message: "type mismatch".into(),
                                left: at_r.to_string(),
                                right: pt_r.to_string(),
                                context: None,
                                left_span: None,
                                right_span: None,
                                left_ty: Box::new(at_r),
                                right_ty: Box::new(pt_r),
                            };
                            checker.report_mismatch_with_notes(e, arg.span(), notes);
                        }
                    }
                }
            }
        }
        if method == "query" || method == "exec" {
            checker.verify_sql_params(&args[0], span);
        }
    }
    checker.defer_bounds(sig, &subs, span);
    Some(ret)
}

/// Check a callee whose type is already known (Func / Named / Var / Error /
/// other). Returns the result type.
pub(crate) fn check_call_callee_type(
    checker: &mut Checker,
    callee: &Expr,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
    call_node: NodeId,
) -> Type {
    // Handle alias-qualified field calls like `f.write()` where `f` is a
    // module alias (`import std.fs as f`). The callee can't be evaluated
    // as an expression because `f` is not a value — resolve through the
    // canonical name directly in funcs/natives.
    if let Expr::Field { obj, name, .. } = callee {
        if let Expr::Ident { name: obj_name, .. } = &**obj {
            if let Some(canon) = checker
                .module_aliases
                .get(obj_name)
                .or_else(|| checker.import_aliases.get(obj_name))
            {
                let canonical = format!("{canon}.{name}");
                // Try funcs first (pure-ZZ functions have full signatures)
                if let Some(sig) = checker.funcs.get(&canonical).cloned() {
                    let (ps, ret, subs) = checker.instantiate(&sig);
                    let param_names: Vec<String> =
                        sig.params.iter().map(|(n, _)| n.clone()).collect();
                    checker.check_args_against(
                        Some(&canonical),
                        &param_names,
                        &ps,
                        &sig.has_default,
                        args,
                        named,
                        span,
                    );
                    checker.defer_bounds(&sig, &subs, span);
                    record_call_resolution(checker, call_node, &canonical, &sig, &subs);
                    return ret.clone();
                }
                // Fall back to natives: accept any arity, return Unit
                return Type::Unit;
            }
        }
    }
    // Handle alias-qualified path calls like `f.write()` where `f` is a
    // module alias. The callee is `Expr::Path { parts: ["f", "write"] }`
    // and can't be evaluated as an expression because `f` is a namespace.
    if let Expr::Path { parts, .. } = callee {
        if parts.len() >= 2 {
            if let Some(canon) = checker
                .module_aliases
                .get(&parts[0])
                .or_else(|| checker.import_aliases.get(&parts[0]))
            {
                let canonical = format!("{canon}.{}", parts[1..].join("."));
                // Pure-ZZ functions have full signatures
                if let Some(sig) = checker.funcs.get(&canonical).cloned() {
                    let (ps, ret, subs) = checker.instantiate(&sig);
                    let param_names: Vec<String> =
                        sig.params.iter().map(|(n, _)| n.clone()).collect();
                    checker.check_args_against(
                        Some(&canonical),
                        &param_names,
                        &ps,
                        &sig.has_default,
                        args,
                        named,
                        span,
                    );
                    checker.defer_bounds(&sig, &subs, span);
                    checker.used_names.insert(canonical.clone());
                    record_call_resolution(checker, call_node, &canonical, &sig, &subs);
                    return ret.clone();
                }
                // Canonical name not found in funcs: fall through to normal
                // error reporting (e.g. undefined variable `fs.delete`).
                // reporting (e.g. undefined variable `fs.delete`).
            }
        }
    }
    let callee_t = checker.check_expr(callee);
    let callee_t = checker.unifier.resolve(&callee_t);
    match callee_t {
        Type::Func(ps, ret) => {
            let pnames: Vec<String> = (0..ps.len()).map(|i| format!("_{i}")).collect();
            checker.check_args_against(None, &pnames, &ps, &[], args, named, span);
            *ret
        }
        Type::Named(name) => match zz_checker_core::lookup_std(&checker.funcs, &name).cloned() {
            Some(sig) => {
                let (ps, ret, subs) = checker.instantiate(&sig);
                let param_names: Vec<String> = sig.params.iter().map(|(n, _)| n.clone()).collect();
                checker.check_args_against(
                    Some(short_name(&name)),
                    &param_names,
                    &ps,
                    &sig.has_default,
                    args,
                    named,
                    span,
                );
                checker.defer_bounds(&sig, &subs, span);
                let key = lookup_std_key(&checker.funcs, &name).unwrap_or_else(|| name.clone());
                record_call_resolution(checker, call_node, &key, &sig, &subs);
                ret
            }
            None => {
                // Sherlock: suggest the closest known function so a typo
                // (`lenght`, `get_var`) points at the fix instead of a dead end.
                let mut diag = DiagKind::UnknownFunction {
                    name: name.to_string(),
                    span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(span);
                let candidates: Vec<String> = checker
                    .funcs
                    .keys()
                    .flat_map(|k| {
                        let mut v = vec![k.clone()];
                        if let Some(bare) = k.rsplit('.').next() {
                            if bare != k {
                                v.push(bare.to_string());
                            }
                        }
                        v
                    })
                    .collect();
                let refs: Vec<&str> = candidates.iter().map(|s| s.as_str()).collect();
                let top = suggest_top3(&name, &refs);
                if top.len() == 1 {
                    diag = diag.with_note(format!(
                        "did you mean to call `{}` instead of calling a value of type `{name}`?",
                        top[0]
                    ));
                } else if !top.is_empty() {
                    let names: Vec<String> = top.iter().map(|s| s.to_string()).collect();
                    diag = diag.with_note(format!(
                        "did you mean to call `{}` instead of calling a value of type `{name}`?",
                        names.join("`, `")
                    ));
                }
                checker.errors.push(diag);
                Type::Unit
            }
        },
        Type::Var(_) => {
            if !checker.had_undefined_var {
                let mut diag = DiagKind::CannotCallNonCallable {
                    ty: "unknown".into(),
                    span,
                    custom_message: Some(
                        "cannot call a value whose type could not be inferred".into(),
                    ),
                }
                .into_raw();
                diag.span = Some(span);
                checker.errors.push(diag);
            }
            Type::Error
        }
        Type::Error => Type::Error,
        other => {
            if !checker.had_undefined_var {
                let mut diag = DiagKind::CannotCallNonCallable {
                    ty: format!("`{other}`"),
                    span,
                    custom_message: Some(format!("cannot call a value of type `{other}`")),
                }
                .into_raw();
                diag.span = Some(span);
                checker.errors.push(diag);
            }
            Type::Error
        }
    }
}

/// Resolve a selective-import alias (e.g. bare `squared` from `import m(squared)`
/// becomes `m.squared`). Returns the (possibly rewritten) callee expression.
pub(crate) fn check_call_resolve_alias(checker: &mut Checker, callee: &Expr) -> Expr {
    let Expr::Ident {
        name,
        span,
        node_id,
    } = callee
    else {
        return callee.clone();
    };
    if checker.funcs.contains_key(name) || checker.env.iter().any(|s| s.contains_key(name)) {
        return callee.clone();
    }
    let Some(qualified) = checker.import_aliases.get(name).cloned() else {
        return callee.clone();
    };
    checker.used_names.insert(name.clone());
    Expr::Path {
        parts: qualified.split('.').map(str::to_string).collect(),
        span: *span,
        node_id: *node_id,
    }
}

/// Handle direct-name calls: removed APIs, math constants, sqlz,
/// print builtin, standard functions, unknown suggestions.
/// Returns `Some(Type)` when handled, `None` to fall through to path
/// method dispatch or callee-type checking.
pub(crate) fn check_call_direct_name(
    checker: &mut Checker,
    direct_name: &Option<String>,
    callee: &Expr,
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
    call_node: NodeId,
) -> Option<Type> {
    let Some(name) = direct_name else {
        return None;
    };
    // Resolve import-alias heads for dotted names (`tkeys.up` → `tui.keys.up`)
    // and bare names imported selectively (`up` → `tui.keys.up`) so calls
    // resolve under the canonical namespace the function was registered under.
    // Local definitions take precedence: try `name` as-is first, then the
    // alias-resolved canonical path.
    // Both import_aliases (selective/wildcard imports) and module_aliases
    // (full `import X as Y` imports) are checked for alias resolution.
    let resolved = if name.contains('.') {
        if let Some((head, rest)) = name.split_once('.') {
            let canon = checker
                .import_aliases
                .get(head)
                .or_else(|| checker.module_aliases.get(head))
                .cloned();
            canon
                .map(|c| format!("{c}.{rest}"))
                .unwrap_or_else(|| name.clone())
        } else {
            name.clone()
        }
    } else {
        checker
            .import_aliases
            .get(name)
            .or_else(|| checker.module_aliases.get(name))
            .cloned()
            .unwrap_or_else(|| name.clone())
    };
    // Mark the callee as used under whichever spelling is registered.
    for candidate in [name.clone(), resolved.clone()] {
        if checker.funcs.contains_key(&candidate) {
            checker.used_names.insert(candidate);
        }
    }
    if let Some(ret) = check_call_removed_api(checker, name, args, named, span) {
        return Some(ret);
    }
    if let Some(t) = check_call_math_const(checker, name, args, named, span) {
        return Some(t);
    }
    if let Some(t) = check_call_sqlz(checker, name, callee, args, named, span, call_node) {
        return Some(t);
    }
    if let Expr::Path { parts, .. } = callee {
        checker.lint_http_path_call(parts, args, span);
    }
    if let Some(t) = check_call_print_builtin(checker, name, args, named, span, call_node) {
        return Some(t);
    }
    // Deprecated stdlib APIs report their successor before the import gate,
    // so `str.length(name)` without `import std.str` gets a one-step fix
    // (`len(name)`) instead of "add import" then "use len instead".
    if let Some(ret) = check_call_deprecated(checker, name, &resolved, args, named, span) {
        return Some(ret);
    }
    if !checker.method_shadow_call(callee, args, named) {
        // Gate the std.* canonical fallback on import: `math.sin` without
        // `import std.math` must not resolve via canonical_std_name.
        // Alias-resolved names (e.g. `tkeys.up` → `tui.keys.up`) are already
        // gated because the alias implies the module is imported.
        let name_for_std = if resolved != *name { &resolved } else { name };
        let std_gated = if name_for_std.contains('.') {
            // The module head is the first component, or the second for
            // `std.*` names (`std.math.sin` → head = "math").
            let head = if name_for_std.starts_with("std.") {
                name_for_std.split('.').nth(1).unwrap_or(name_for_std)
            } else {
                name_for_std.split('.').next().unwrap_or(name_for_std)
            };
            if is_std_module_head(head) {
                let module_key = format!("std.{head}");
                // 1. Full import: `import std.math` → imports has ("math", _).
                // 2. Module alias: `import std.math as m` → module_aliases has m → "std.math".
                // 3. Aliased full import: `import std.math as m` → imports has ("m", _), module_aliases has m → "std.math".
                // 4. Selective/wildcard import: `import std.math(sin)` → import_aliases has sin → "std.math.sin".
                checker.imports.iter().any(|(alias, _)| alias == head)
                    || checker.module_aliases.values().any(|v| v == &module_key)
                    || checker.imports.iter().any(|(alias, _)| {
                        checker
                            .module_aliases
                            .get(alias)
                            .is_some_and(|v| v == &module_key)
                    })
                    || checker
                        .import_aliases
                        .values()
                        .any(|v| v == &module_key || v.starts_with(&format!("{module_key}.")))
            } else {
                true // Non-std dotted names (e.g. app.foo) are not gated
            }
        } else {
            true // Bare names are builtins, always available
        };

        if std_gated {
            // Try the name as-is first (local module definitions), then the
            // alias-resolved canonical path (cross-module imports).
            let sig = zz_checker_core::lookup_std(&checker.funcs, name)
                .cloned()
                .or_else(|| zz_checker_core::lookup_std(&checker.funcs, &resolved).cloned());
            if let Some(sig) = sig {
                let used = if checker.funcs.contains_key(name) {
                    name.clone()
                } else {
                    resolved.clone()
                };
                let key = lookup_std_key(&checker.funcs, name)
                    .or_else(|| lookup_std_key(&checker.funcs, &resolved))
                    .unwrap_or_else(|| used.clone());
                checker.used_names.insert(used.clone());
                let (ps, ret, subs) = checker.instantiate(&sig);
                record_call_resolution(checker, call_node, &key, &sig, &subs);
                if let Some(t) = check_call_input_range(
                    checker,
                    name,
                    args,
                    named,
                    &sig,
                    ret.clone(),
                    &subs,
                    span,
                ) {
                    return Some(t);
                }
                let pnames: Vec<String> = sig.params.iter().map(|(n, _)| n.clone()).collect();
                checker.check_args_against(
                    Some(short_name(name)),
                    &pnames,
                    &ps,
                    &sig.has_default,
                    args,
                    named,
                    span,
                );
                checker.defer_bounds(&sig, &subs, span);
                return Some(ret);
            }
        }
    }
    check_call_unknown_suggestion(checker, name, callee, args, span)
}

#[cfg(test)]
mod impl_id_tests {
    use super::*;
    use std::collections::HashMap;
    use zz_checker_core::{ImplEntry, TraitSig};
    use zz_span_ast::ast::{Expr, NodeId};
    use zz_types::Type;

    fn setup_checker() -> Checker {
        let mut checker = Checker::new(
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        let draw_sig = FuncSig {
            generics: Vec::new(),
            bounds: Vec::new(),
            params: vec![(
                "self".to_string(),
                Type::Struct("Circle".to_string(), Vec::new()),
            )],
            has_default: vec![false],
            ret: Type::Str,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        };
        // Register the Draw trait.
        checker.traits.insert(
            "Draw".to_string(),
            TraitSig {
                methods: HashMap::from([("draw".to_string(), draw_sig.clone())]),
                deprecated: None,
            },
        );
        // Register the Circle struct.
        checker.structs.insert(
            "Circle".to_string(),
            zz_checker_core::StructSig {
                generics: Vec::new(),
                fields: Vec::new(),
            },
        );
        // Register the impl method sig in funcs (as check_trait_impl would).
        checker
            .funcs
            .insert("Circle.draw".to_string(), draw_sig.clone());
        // Register the impl in impl_table.
        checker.impl_table.insert(
            ("Draw".to_string(), "Circle".to_string()),
            ImplEntry {
                methods: HashMap::from([("draw".to_string(), draw_sig)]),
                span: Span::new(0, 0),
                module: "mymod".to_string(),
            },
        );
        // Add `circle: Circle` to the env so check_expr resolves the receiver.
        checker.env.push(HashMap::from([(
            "circle".to_string(),
            Type::Struct("Circle".to_string(), Vec::new()),
        )]));
        checker
    }

    #[test]
    fn impl_id_populated_for_trait_method_dispatch() {
        let mut checker = setup_checker();
        let obj = Expr::Ident {
            name: "circle".to_string(),
            span: Span::new(0, 0),
            node_id: NodeId(0),
        };
        let result = check_call_field_callee(
            &mut checker,
            &obj,
            "draw".to_string(),
            &[],
            &[],
            Span::new(0, 0),
            NodeId(1),
        );
        assert!(result.is_some(), "method call should resolve to a type");
        let res = checker
            .resolutions
            .get(&NodeId(1))
            .expect("resolution should be recorded for node_id 1");
        match res {
            Resolution::MethodTarget { impl_id, .. } => {
                assert_eq!(
                    impl_id.as_deref(),
                    Some("Draw"),
                    "impl_id should be the trait providing the method"
                );
            }
            other => panic!(
                "expected Resolution::MethodTarget with impl_id, got {:?}",
                other
            ),
        }
    }

    #[test]
    fn impl_id_none_for_builtin_method() {
        let mut checker = Checker::new(
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        // Register a stdlib method on str (e.g. str.len) in funcs only,
        // not in impl_table.
        checker.funcs.insert(
            "str.len".to_string(),
            FuncSig {
                generics: Vec::new(),
                bounds: Vec::new(),
                params: vec![("self".to_string(), Type::Str)],
                has_default: vec![false],
                ret: Type::Int,
                is_extern: false,
                readonly: false,
                extern_c_symbol: None,
            },
        );
        checker
            .env
            .push(HashMap::from([("s".to_string(), Type::Str)]));
        let obj = Expr::Ident {
            name: "s".to_string(),
            span: Span::new(0, 0),
            node_id: NodeId(0),
        };
        let result = check_call_field_callee(
            &mut checker,
            &obj,
            "len".to_string(),
            &[],
            &[],
            Span::new(0, 0),
            NodeId(2),
        );
        assert!(result.is_some(), "builtin method call should resolve");
        let res = checker.resolutions.get(&NodeId(2));
        match res {
            Some(Resolution::MethodTarget { impl_id, .. }) => {
                assert!(
                    impl_id.is_none(),
                    "builtin methods should have impl_id None, got {:?}",
                    impl_id
                );
            }
            other => panic!("expected Resolution::MethodTarget, got {:?}", other),
        }
    }
}
