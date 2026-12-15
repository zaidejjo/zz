//! AST structural-fingerprint verification.
//!
//! M2 verifies three independent properties of the formatted output:
//!
//! 1. **AST fingerprint**: re-parse the formatted source and compare a
//!    structural fingerprint of both ASTs (variant tags, child counts,
//!    identifiers, literal values, operator kinds). Spans are ignored.
//!
//! 2. **Significant-token equivalence**: re-lex the formatted source
//!    and compare the sequence of significant tokens (text content,
//!    skipping trivia). This catches any formatter bug that altered
//!    punctuation, identifier spelling, or token kinds even if the
//!    AST shape still matched by coincidence.
//!
//! 3. **Trivia integrity**: every comment that appeared in the input
//!    must appear, byte-identical, in the formatted output. This
//!    catches accidental loss of comments.
//!
//! All three checks are required; if any fails, the formatter refuses
//! to write the output. Together they implement **Zero Structural
//! Drift**: the formatter can never silently change meaning.

use crate::error::FmtError;
use std::path::Path;
use zz_frontend::ast::*;
use zz_frontend::lexer::lex;
use zz_frontend::parse;
use zz_frontend::token::TokenKind;

/// Fingerprint of an AST: a normalized structural summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    /// Tree of variant tags + child fingerprints.
    pub tree: String,
}

impl Fingerprint {
    pub fn of_program(p: &Program) -> Self {
        let mut s = String::new();
        // Imports may be reordered/hoisted by the formatter, so their
        // fingerprints are collected into a sorted prelude while the
        // non-import statements keep their source order.
        let mut imports: Vec<String> = Vec::new();
        let mut body = String::new();
        for st in &p.stmts {
            if let Stmt::Import {
                path, alias, items, ..
            } = st
            {
                let mut fp = String::from("Import-kw[");
                for part in path {
                    fp.push_str(part);
                    fp.push(',');
                }
                if let Some(a) = alias {
                    fp.push_str("alias=");
                    fp.push_str(a);
                }
                fp_import_items(items, &mut fp);
                fp.push(']');
                imports.push(fp);
            } else {
                fp_stmt(st, &mut body);
            }
        }
        imports.sort();
        s.push_str("Program[");
        for im in imports {
            s.push_str(&im);
        }
        s.push_str(&body);
        s.push(']');
        Fingerprint { tree: s }
    }
}

/// Fingerprint of a selective-import item list: `(PI, sqrt as s, *)`.
fn fp_import_items(items: &[ImportItem], out: &mut String) {
    if items.is_empty() {
        return;
    }
    out.push_str("items[");
    for item in items {
        match item {
            ImportItem::Wildcard { .. } => out.push_str("*,"),
            ImportItem::Named { name, alias, .. } => {
                out.push_str(name);
                if let Some(a) = alias {
                    out.push_str(" as ");
                    out.push_str(a);
                }
                out.push(',');
            }
        }
    }
    out.push(']');
}

fn fp_stmt(s: &Stmt, out: &mut String) {
    match s {
        Stmt::Import {
            path, alias, items, ..
        } => {
            out.push_str("Import-kw[");
            for p in path {
                out.push_str(p);
                out.push(',');
            }
            if let Some(a) = alias {
                out.push_str("alias=");
                out.push_str(a);
            }
            fp_import_items(items, out);
            out.push(']');
        }
        Stmt::Decl {
            ty,
            name,
            value,
            is_const,
            is_state,
            ..
        } => {
            out.push_str("Decl[");
            if *is_state {
                out.push_str("state ");
            }
            if *is_const {
                out.push_str("const ");
            }
            out.push_str(&name.name);
            if let Some(t) = ty {
                out.push(':');
                fp_ty(t, out);
            }
            out.push('=');
            fp_expr(value, out);
            out.push(']');
        }
        Stmt::Func {
            name,
            generics,
            params,
            ret,
            body,
            decorators,
            ..
        } => {
            out.push_str("Func-kw[");
            for dec in decorators {
                out.push('@');
                for p in &dec.path {
                    out.push_str(p);
                    out.push('.');
                }
                out.push('(');
                for a in &dec.args {
                    fp_expr(a, out);
                    out.push(',');
                }
                for (n, v) in &dec.named {
                    out.push_str(&n.name);
                    out.push(':');
                    fp_expr(v, out);
                    out.push(',');
                }
                out.push(')');
            }
            for p in name {
                out.push_str(p);
                out.push('.');
            }
            if !generics.is_empty() {
                out.push('<');
                for g in generics {
                    out.push_str(&g.name.name);
                    out.push(',');
                }
                out.push('>');
            }
            out.push('(');
            for p in params {
                out.push_str(&p.name.name);
                if let Some(t) = &p.ty {
                    out.push(':');
                    fp_ty(t, out);
                }
                out.push(',');
            }
            out.push(')');
            if let Some(r) = ret {
                out.push_str("->");
                fp_ty(r, out);
            }
            out.push('{');
            for st in &body.stmts {
                fp_stmt(st, out);
            }
            out.push_str("}]");
        }
        Stmt::Return { value, .. } => {
            out.push_str("Return-kw[");
            if let Some(v) = value {
                fp_expr(v, out);
            }
            out.push(']');
        }
        Stmt::Struct {
            name,
            generics,
            fields,
            ..
        } => {
            out.push_str("Struct-kw[");
            for p in name {
                out.push_str(p);
                out.push('.');
            }
            out.push('<');
            for g in generics {
                out.push_str(&g.name);
                out.push(',');
            }
            out.push('>');
            out.push('{');
            for (n, t) in fields {
                out.push_str(&n.name);
                out.push(':');
                fp_ty(t, out);
                out.push(',');
            }
            out.push_str("}]");
        }
        Stmt::TypeAlias {
            name,
            generics,
            target,
            ..
        } => {
            out.push_str("TypeAlias-kw[");
            for p in name {
                out.push_str(p);
                out.push('.');
            }
            out.push('<');
            for g in generics {
                out.push_str(&g.name);
                out.push(',');
            }
            out.push('>');
            out.push('=');
            fp_ty(target, out);
            out.push_str("}]");
        }
        Stmt::Enum {
            name,
            generics,
            variants,
            ..
        } => {
            out.push_str("Enum-kw[");
            for p in name {
                out.push_str(p);
                out.push('.');
            }
            out.push('<');
            for g in generics {
                out.push_str(&g.name);
                out.push(',');
            }
            out.push('>');
            out.push('{');
            for (v, p) in variants {
                out.push_str(&v.name);
                out.push('(');
                if let Some(t) = p {
                    fp_ty(t, out);
                }
                out.push(')');
                out.push(',');
            }
            out.push_str("}]");
        }
        Stmt::Impl {
            name,
            generics,
            methods,
            trait_name,
            ..
        } => {
            out.push_str("Impl-kw[");
            if let Some(t) = trait_name {
                out.push_str("for ");
                for p in t {
                    out.push_str(p);
                    out.push('.');
                }
                out.push(' ');
            }
            for p in name {
                out.push_str(p);
                out.push('.');
            }
            out.push('<');
            for g in generics {
                out.push_str(&g.name);
                out.push(',');
            }
            out.push('>');
            out.push('{');
            for m in methods {
                fp_stmt(m, out);
            }
            out.push_str("}]");
        }
        Stmt::Trait { name, methods, .. } => {
            out.push_str("Trait-kw[");
            for p in name {
                out.push_str(p);
                out.push('.');
            }
            out.push('{');
            for m in methods {
                out.push_str("func ");
                out.push_str(&m.name);
                out.push('(');
                for p in &m.params {
                    out.push_str(&p.name.name);
                    if let Some(t) = &p.ty {
                        out.push(':');
                        fp_ty(t, out);
                    }
                    out.push(',');
                }
                out.push(')');
                if let Some(r) = &m.ret {
                    out.push_str("->");
                    fp_ty(r, out);
                }
                out.push(';');
            }
            out.push_str("}]");
        }
        Stmt::For {
            vars, iter, body, ..
        } => {
            out.push_str("For-kw[");
            for v in vars {
                out.push_str(&v.name);
                out.push(',');
            }
            out.push_str("in ");
            fp_expr(iter, out);
            out.push('{');
            for st in &body.stmts {
                fp_stmt(st, out);
            }
            out.push_str("}]");
        }
        Stmt::Break { .. } => out.push_str("Break-kw[]"),
        Stmt::Continue { .. } => out.push_str("Continue-kw[]"),
        Stmt::Defer { expr, .. } => {
            out.push_str("Defer-kw[");
            fp_expr(expr, out);
            out.push(']');
        }
        Stmt::Atomic { body, .. } => {
            out.push_str("Atomic-kw[");
            for s in &body.stmts {
                fp_stmt(s, out);
            }
            out.push(']');
        }
        Stmt::Assign { target, value, .. } => {
            out.push_str("Assign[");
            fp_expr(target, out);
            out.push('=');
            fp_expr(value, out);
            out.push(']');
        }
        Stmt::CompoundAssign {
            target, op, value, ..
        } => {
            out.push_str("CompoundAssign[");
            fp_expr(target, out);
            out.push_str(op.symbol());
            out.push('=');
            fp_expr(value, out);
            out.push(']');
        }
        Stmt::Destructure { pat, value, .. } => {
            out.push_str("Destructure[");
            fp_pattern(pat, out);
            out.push('=');
            fp_expr(value, out);
            out.push(']');
        }
        Stmt::ExternBlock { abi, items, .. } => {
            out.push_str("Extern[");
            out.push_str(abi);
            for item in items {
                out.push_str(&item.name.name);
                out.push('(');
                for p in &item.params {
                    out.push_str(&p.name.name);
                    if let Some(t) = &p.ty {
                        out.push(':');
                        fp_ty(t, out);
                    }
                    out.push(',');
                }
                out.push(')');
                if let Some(r) = &item.ret {
                    out.push_str("->");
                    fp_ty(r, out);
                }
            }
            out.push(']');
        }
        Stmt::Link { lib, .. } => {
            out.push_str("Link[");
            out.push_str(lib);
            out.push(']');
        }
        Stmt::Expr(e) => fp_expr(e, out),
    }
}

fn fp_pattern(p: &Pattern, out: &mut String) {
    match p {
        Pattern::Wildcard { .. } => out.push('_'),
        Pattern::Binding { name, .. } => out.push_str(&name.name),
        Pattern::Literal { value, .. } => fp_lit(value, out),
        Pattern::Variant { name, arg, .. } => {
            out.push('.');
            out.push_str(name);
            if let Some(a) = arg {
                out.push('(');
                fp_pattern(a, out);
                out.push(')');
            }
        }
        Pattern::Tuple { pats, .. } => {
            out.push('(');
            for p in pats {
                fp_pattern(p, out);
                out.push(',');
            }
            out.push(')');
        }
        Pattern::Or { pats, .. } => {
            out.push('(');
            for p in pats {
                fp_pattern(p, out);
                out.push('|');
            }
            out.push(')');
        }
    }
}

fn fp_ty(t: &Ty, out: &mut String) {
    match &t.kind {
        TyKind::Int => out.push_str("int"),
        TyKind::Float => out.push_str("float"),
        TyKind::Bool => out.push_str("bool"),
        TyKind::Str => out.push_str("str"),
        TyKind::Unit => out.push_str("unit"),
        TyKind::Void => out.push_str("void"),
        TyKind::Ptr { mutable, inner } => {
            out.push_str(if *mutable { "*mut" } else { "*const" });
            fp_ty(inner, out);
        }
        TyKind::Tuple(items) => {
            out.push('(');
            for t in items {
                fp_ty(t, out);
                out.push(',');
            }
            out.push(')');
        }
        TyKind::Option(inner) => {
            out.push_str("Option[");
            fp_ty(inner, out);
            out.push(']');
        }
        TyKind::Result(ok, err) => {
            out.push_str("Result[");
            fp_ty(ok, out);
            out.push(',');
            fp_ty(err, out);
            out.push(']');
        }
        TyKind::Func(args, ret) => {
            out.push_str("Fn[");
            for a in args {
                fp_ty(a, out);
                out.push(',');
            }
            fp_ty(ret, out);
            out.push(']');
        }
        TyKind::Array(inner) => {
            out.push('[');
            fp_ty(inner, out);
            out.push(']');
        }
        TyKind::Dict(k, v) => {
            out.push('{');
            fp_ty(k, out);
            out.push(':');
            fp_ty(v, out);
            out.push('}');
        }
        TyKind::Union(items) => {
            for t in items {
                fp_ty(t, out);
                out.push('|');
            }
        }
        TyKind::Named(name, args) => {
            out.push_str(name);
            if !args.is_empty() {
                out.push('<');
                for a in args {
                    fp_ty(a, out);
                    out.push(',');
                }
                out.push('>');
            }
        }
    }
}

fn fp_lit(l: &Lit, out: &mut String) {
    match l {
        Lit::Int(n) => {
            out.push_str("Int(");
            out.push_str(&n.to_string());
            out.push(')');
        }
        Lit::Float(f) => {
            out.push_str("Float(");
            out.push_str(&f.to_string());
            out.push(')');
        }
        Lit::Str(s) => {
            out.push_str("Str(");
            out.push_str(s);
            out.push(')');
        }
        Lit::Bool(b) => {
            out.push_str("Bool(");
            out.push_str(&b.to_string());
            out.push(')');
        }
    }
}

fn fp_expr(e: &Expr, out: &mut String) {
    match e {
        Expr::Int { value, .. } => {
            out.push_str("Int(");
            out.push_str(&value.to_string());
            out.push(')');
        }
        Expr::Float { value, .. } => {
            out.push_str("Float(");
            out.push_str(&value.to_string());
            out.push(')');
        }
        Expr::Str { value, .. } => {
            out.push_str("Str(");
            out.push_str(value);
            out.push(')');
        }
        Expr::Bool { value, .. } => {
            out.push_str("Bool(");
            out.push_str(&value.to_string());
            out.push(')');
        }
        Expr::Ident { name, .. } => out.push_str(name),
        Expr::Path { parts, .. } => {
            for p in parts {
                out.push_str(p);
                out.push('.');
            }
        }
        Expr::Is { expr, ty, .. } => {
            out.push_str("Is(");
            fp_expr(expr, out);
            out.push(',');
            fp_ty(ty, out);
            out.push(')');
        }
        Expr::Fmt { parts, .. } => {
            out.push_str("Fmt[");
            for p in parts {
                match p {
                    FmtPart::Text(t) => {
                        out.push_str("T(");
                        out.push_str(t);
                        out.push(')');
                    }
                    FmtPart::Expr(e, spec) => {
                        out.push_str("E(");
                        fp_expr(e, out);
                        if let Some(s) = spec {
                            out.push(':');
                            out.push_str(s);
                        }
                        out.push(')');
                    }
                }
            }
            out.push(']');
        }
        Expr::Paren { expr, .. } => {
            out.push('(');
            fp_expr(expr, out);
            out.push(')');
        }
        Expr::Tuple { items, .. } => {
            out.push_str("Tuple[");
            for it in items {
                fp_expr(it, out);
                out.push(',');
            }
            out.push(']');
        }
        Expr::Unary { op, expr, .. } => {
            out.push('(');
            out.push_str(op.symbol());
            fp_expr(expr, out);
            out.push(')');
        }
        Expr::Binary {
            op, left, right, ..
        } => {
            out.push('(');
            fp_expr(left, out);
            out.push_str(op.symbol());
            fp_expr(right, out);
            out.push(')');
        }
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            fp_expr(callee, out);
            out.push('(');
            for a in args {
                fp_expr(a, out);
                out.push(',');
            }
            for (n, v) in named {
                out.push_str(&n.name);
                out.push('=');
                fp_expr(v, out);
                out.push(',');
            }
            out.push(')');
        }
        Expr::Closure { params, body, .. } => {
            out.push_str("Closure[");
            for p in params {
                out.push_str(&p.name.name);
                if let Some(t) = &p.ty {
                    out.push(':');
                    fp_ty(t, out);
                }
                out.push(',');
            }
            out.push_str("=>");
            fp_expr(body, out);
            out.push(']');
        }
        Expr::If {
            cond, then, els, ..
        } => {
            out.push_str("If[");
            fp_expr(cond, out);
            out.push('{');
            for s in &then.stmts {
                fp_stmt(s, out);
            }
            out.push('}');
            if let Some(e) = els {
                out.push_str("else");
                fp_expr(e, out);
            }
            out.push(']');
        }
        Expr::While { cond, body, .. } => {
            out.push_str("While[");
            fp_expr(cond, out);
            out.push('{');
            for s in &body.stmts {
                fp_stmt(s, out);
            }
            out.push_str("}]");
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            out.push_str("Match[");
            fp_expr(scrutinee, out);
            for a in arms {
                fp_pattern(&a.pat, out);
                out.push_str("=>");
                fp_expr(&a.body, out);
            }
            out.push(']');
        }
        Expr::IfLet {
            pat,
            value,
            then,
            els,
            ..
        } => {
            out.push_str("IfLet[");
            fp_pattern(pat, out);
            out.push('=');
            fp_expr(value, out);
            out.push('{');
            for s in &then.stmts {
                fp_stmt(s, out);
            }
            out.push('}');
            if let Some(e) = els {
                out.push_str("else");
                fp_expr(e, out);
            }
            out.push(']');
        }
        Expr::Try { expr, .. } => {
            out.push_str("Try[");
            fp_expr(expr, out);
            out.push(']');
        }
        Expr::Block(b) => {
            out.push_str("Block[{");
            for s in &b.stmts {
                fp_stmt(s, out);
            }
            out.push_str("}]");
        }
        Expr::Variant { name, arg, .. } => {
            out.push('.');
            out.push_str(name);
            if let Some(a) = arg {
                out.push('(');
                fp_expr(a, out);
                out.push(')');
            }
        }
        Expr::Break { .. } => out.push_str("Break"),
        Expr::Continue { .. } => out.push_str("Continue"),
        Expr::Array { elems, .. } => {
            out.push_str("Array[");
            for e in elems {
                fp_expr(e, out);
                out.push(',');
            }
            out.push(']');
        }
        Expr::Dict { entries, .. } => {
            out.push_str("Dict[");
            for (k, v) in entries {
                fp_expr(k, out);
                out.push(':');
                fp_expr(v, out);
                out.push(',');
            }
            out.push(']');
        }
        Expr::Field { obj, name, .. } => {
            fp_expr(obj, out);
            out.push('.');
            out.push_str(name);
        }
        Expr::Range { start, end, .. } => {
            fp_expr(start, out);
            out.push_str("..");
            fp_expr(end, out);
        }
        Expr::StructInit { name, fields, .. } => {
            out.push_str(name);
            out.push('{');
            for (n, v) in fields {
                out.push_str(n);
                out.push(':');
                fp_expr(v, out);
                out.push(',');
            }
            out.push('}');
        }
        Expr::Index { obj, index, .. } => {
            fp_expr(obj, out);
            out.push('[');
            fp_expr(index, out);
            out.push(']');
        }
        Expr::Slice {
            obj, start, end, ..
        } => {
            fp_expr(obj, out);
            out.push('[');
            if let Some(s) = start {
                fp_expr(s, out);
            }
            out.push(':');
            if let Some(e) = end {
                fp_expr(e, out);
            }
            out.push(']');
        }
        Expr::ListComp {
            body,
            var,
            iter,
            filter,
            ..
        } => {
            out.push_str("ListComp[");
            fp_expr(body, out);
            out.push_str("for ");
            out.push_str(&var.name);
            out.push_str(" in ");
            fp_expr(iter, out);
            if let Some(f) = filter {
                out.push_str("if ");
                fp_expr(f, out);
            }
            out.push(']');
        }
    }
}

/// Lex `source` and return the sequence of significant-token texts
/// (whitespace, comments, and StmtEnd newlines stripped).
///
/// String tokens (`Str`/`StrFmt`) compare by **raw source slice**, not
/// decoded value: `"a\x0ab"` and `"a\nb"` decode identically but are
/// different source spellings. The formatter is lossless and must preserve
/// the exact spelling (escapes, `"` vs `"""`, interpolation layout), so
/// verification enforces raw equality.
fn significant_token_sequence(source: &str) -> Vec<String> {
    let lexed = lex(source);
    let mut seq = Vec::new();
    for t in &lexed.tokens {
        match t.kind {
            TokenKind::Eof => break,
            // StmtEnd newlines are pure trivia for verification purposes.
            TokenKind::StmtEnd => continue,
            _ => {
                let s = t.span.start as usize;
                let e = (t.span.end as usize).min(source.len());
                if e > s {
                    seq.push(source[s..e].to_string());
                }
            }
        }
    }
    seq
}

/// Drop trailing commas in container layouts and match-arm separators.
///
/// The emitters' maximum-1-line container layout never renders trailing
/// commas, while hand-written source often includes them (e.g. `match`
/// arms ended with `,`, including arm separators on the next line). Since
/// the AST carries no trailing-comma flag, verification normalizes both
/// sides so trailing commas never count as structural drift.
fn normalize_trailing_commas(seq: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(seq.len());
    let mut i = 0;
    while i < seq.len() {
        let next = seq.get(i + 1).map(String::as_str);
        if seq[i] == "," && next.is_some_and(arm_start) {
            i += 1;
            continue;
        }
        // Integer literals may be written with `_` separators or leading
        // zeros; the AST normalizes their value, so compare canonically.
        if is_digits(&seq[i]) {
            if let Ok(n) = seq[i].replace('_', "").parse::<u64>() {
                out.push(n.to_string());
                i += 1;
                continue;
            }
        }
        out.push(seq[i].clone());
        i += 1;
    }
    out
}

/// True when `tok` is a plain integer literal (digits and `_` separators).
fn is_digits(tok: &str) -> bool {
    !tok.is_empty() && tok.bytes().all(|b| b.is_ascii_digit() || b == b'_')
}

/// Canonicalize function-type syntax: `func(A) -> R` and `(A) -> R` are
/// equivalent spellings of the same type (the AST stores only
/// `TyKind::Func`), so a `func` keyword that directly precedes `(` is
/// stripped before comparing. `func` followed by `(` only occurs in
/// function-type position — declarations always have an identifier between
/// `func` and `(`.
fn normalize_func_types(seq: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(seq.len());
    let mut i = 0;
    while i < seq.len() {
        if seq[i] == "func" && seq.get(i + 1).map(String::as_str) == Some("(") {
            i += 1;
            continue;
        }
        out.push(seq[i].clone());
        i += 1;
    }
    out
}

/// Treat `=` and `:` as equivalent when they separate named arguments.
/// This lets `@test(should_panic = true)` (spec style) and
/// `@test(should_panic: true)` (canonical ZZ) compare equal under the
/// formatter's token-sequence check. Both are accepted by the parser.
fn normalize_named_arg_sep(seq: &[String]) -> Vec<String> {
    // Only `=` inside parentheses/brackets (call arguments / decorators) is
    // canonicalized so top-level assignments (`x = 1`) remain distinct.
    let mut out = Vec::with_capacity(seq.len());
    let mut depth: i32 = 0;
    for tok in seq {
        match tok.as_str() {
            "(" | "[" => {
                depth += 1;
                out.push(tok.clone());
            }
            ")" | "]" => {
                depth = (depth - 1).max(0);
                out.push(tok.clone());
            }
            "=" if depth > 0 => out.push(":".to_string()),
            _ => out.push(tok.clone()),
        }
    }
    out
}

/// Comma is "arm-start" when the next token begins a match arm or closes a
/// container: `_`, `.variant`, literal, string, bool literal, or a closing
/// delimiter. Bool literals (`true`/`false`) are valid match-arm patterns,
/// so a comma before one is an arm separator the emitter drops; normalize it
/// away symmetrically on input and formatted output.
fn arm_start(tok: &str) -> bool {
    matches!(tok, ")" | "]" | "}" | "_" | "(" | "true" | "false")
        || tok.starts_with('.')
        || tok.starts_with('"')
        || tok.chars().next().is_some_and(|c| c.is_ascii_digit())
}

/// Canonicalize embedded-struct shorthand: `Base: Base` (explicit) and
/// `Base` (shorthand) parse to the same AST — in struct definitions and in
/// struct literals (`Base: Base{...}` vs `Base{...}`) — while the emitter
/// always prints the shorthand. Collapse `Ident : Ident` (same ident twice)
/// when followed by `{`, `,`, or `}`. Applied to both sides, so it can only
/// equate spellings the parser already treats as identical.
fn normalize_struct_shorthand(seq: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(seq.len());
    let mut i = 0;
    while i < seq.len() {
        if i + 2 < seq.len()
            && seq[i + 1] == ":"
            && seq[i + 2] == seq[i]
            && is_ident(&seq[i])
            && seq
                .get(i + 3)
                .is_some_and(|t| t == "{" || t == "," || t == "}")
        {
            out.push(seq[i].clone());
            i += 3;
            continue;
        }
        out.push(seq[i].clone());
        i += 1;
    }
    out
}

/// True when `tok` looks like a plain identifier (not an operator, brace,
/// keyword-ish punctuation, or string literal wrapper).
fn is_ident(tok: &str) -> bool {
    !tok.is_empty()
        && tok.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !tok.starts_with('"')
        && !tok.bytes().next().is_some_and(|b| b.is_ascii_digit())
}

/// Split a normalized token sequence into (sorted import statements, rest).
/// The formatter hoists `import` statements to the top of the file, so
/// verification compares imports as an order-insensitive set while keeping
/// the body's token order intact.
fn split_imports(seq: &[String]) -> (Vec<String>, Vec<String>) {
    let mut imports: Vec<String> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < seq.len() {
        let mut j = i;
        let mut is_import = false;
        if seq.get(j).is_some_and(|t| t == "pub") {
            j += 1;
        }
        if seq.get(j).is_some_and(|t| t == "import") {
            is_import = true;
            j += 1;
            // path: `ident ('.' ident)*`
            if seq.get(j).is_some_and(|t| t != ".") {
                j += 1;
                while seq.get(j).is_some_and(|t| t == ".") && seq.get(j + 1).is_some() {
                    j += 2;
                }
            }
            // optional selective/wildcard items: `(a, b as c, *)`.
            // Consumed as balanced parens so reordered selective imports
            // still compare as an order-insensitive set.
            if seq.get(j).is_some_and(|t| t == "(") {
                let mut depth = 0i32;
                while j < seq.len() {
                    if seq[j] == "(" {
                        depth += 1;
                    } else if seq[j] == ")" {
                        depth -= 1;
                        j += 1;
                        if depth == 0 {
                            break;
                        }
                        continue;
                    }
                    j += 1;
                }
            }
            // optional `as ident`
            if seq.get(j).is_some_and(|t| t == "as") {
                j += 1;
                if seq.get(j).is_some() {
                    j += 1;
                }
            }
        }
        if is_import {
            imports.push(seq[i..j].join(" "));
            i = j;
        } else {
            rest.push(seq[i].clone());
            i += 1;
        }
    }
    imports.sort();
    (imports, rest)
}
/// Extract all comments from `source` in source order.
///
/// Uses the lexer's trivia classification (not a naive byte scan) so
/// `//` or `/*` sequences *inside string literals* are never mistaken
/// for comments. Returns the raw comment text byte-identical.
fn extract_comments(source: &str) -> Vec<String> {
    let lexed = lex(source);
    let mut out = Vec::new();
    for t in &lexed.tokens {
        for tr in &t.leading {
            if tr.kind == zz_frontend::token::TriviaKind::Comment {
                let s = tr.span.start as usize;
                let e = (tr.span.end as usize).min(source.len());
                if e > s {
                    out.push(source[s..e].to_string());
                }
            }
        }
    }
    out
}

/// Strong verification: the formatted output must match the input on
/// three independent axes — AST shape, significant-token sequence,
/// and comment coverage. Returns `Ok(())` only when all three pass.
pub fn verify(
    path: &Path,
    original: &Program,
    original_src: &str,
    formatted_src: &str,
) -> Result<(), FmtError> {
    // 1. Re-parse must succeed (hard errors only; warnings don't block).
    let parsed = parse(formatted_src);
    if parsed
        .errors
        .iter()
        .any(|d| d.severity == zz_frontend::diag::Severity::Error)
    {
        let summary = parsed
            .errors
            .iter()
            .filter(|d| d.severity == zz_frontend::diag::Severity::Error)
            .map(|e| e.message.clone())
            .collect::<Vec<_>>()
            .join("; ");
        return Err(FmtError::Parse {
            path: path.to_path_buf(),
            summary,
        });
    }

    // 2. AST fingerprints must match.
    let a = Fingerprint::of_program(original);
    let b = Fingerprint::of_program(&parsed.program);
    if a != b {
        return Err(FmtError::Verify {
            path: path.to_path_buf(),
            mismatch: format!(
                "AST fingerprint differs\n  input:    {}\n  formatted:{}",
                a.tree, b.tree
            ),
        });
    }

    // 3. Significant-token sequences must match. Trailing commas are
    //    normalized on both sides (the emitter never produces them) and
    //    imports are compared as an order-insensitive set (the emitter
    //    hoists them to the top of the file). Named-arg separators `:` and
    //    `=` are treated as equivalent so `@test(should_panic = true)` and
    //    `@test(should_panic: true)` verify as identical — see
    //    `parse_call_args` alias for test decorators.
    let orig_tokens =
        normalize_func_types(&normalize_struct_shorthand(&normalize_trailing_commas(
            &normalize_named_arg_sep(&significant_token_sequence(original_src)),
        )));
    let new_tokens = normalize_func_types(&normalize_struct_shorthand(&normalize_trailing_commas(
        &normalize_named_arg_sep(&significant_token_sequence(formatted_src)),
    )));
    let (orig_imports, orig_rest) = split_imports(&orig_tokens);
    let (new_imports, new_rest) = split_imports(&new_tokens);
    if orig_imports != new_imports || orig_rest != new_rest {
        if orig_imports != new_imports {
            return Err(FmtError::Verify {
                path: path.to_path_buf(),
                mismatch: format!(
                    "import set differs\n  input:    {:?}\n  formatted: {:?}",
                    orig_imports, new_imports
                ),
            });
        }
        let summary = diff_token_sequences(&orig_rest, &new_rest);
        return Err(FmtError::Verify {
            path: path.to_path_buf(),
            mismatch: format!("token sequence differs\n{summary}"),
        });
    }

    // 4. Every comment in the original must appear in the formatted
    //    output.
    for c in extract_comments(original_src) {
        if !formatted_src.contains(c.as_str()) {
            return Err(FmtError::Verify {
                path: path.to_path_buf(),
                mismatch: format!("comment dropped: `{c}`"),
            });
        }
    }

    Ok(())
}

/// Produce a short summary of where two token sequences diverge.
fn diff_token_sequences(a: &[String], b: &[String]) -> String {
    let mut out = String::new();
    let n = a.len().min(b.len());
    let mut first_diff: Option<usize> = None;
    for i in 0..n {
        if a[i] != b[i] {
            first_diff = Some(i);
            break;
        }
    }
    match first_diff {
        Some(i) => {
            let lo = i.saturating_sub(2);
            let hi = (i + 3).min(a.len()).min(b.len());
            out.push_str(&format!(
                "first divergence at token #{i}\n  input context:    {:?}\n  formatted context: {:?}",
                &a[lo..hi],
                &b[lo..hi],
            ));
            if a.len() != b.len() {
                out.push_str(&format!(
                    "\n  (input has {} tokens, formatted has {})",
                    a.len(),
                    b.len()
                ));
            }
        }
        None => {
            out.push_str(&format!(
                "length mismatch: input={}, formatted={}",
                a.len(),
                b.len()
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_of_program_matches_for_identical_inputs() {
        let src = "x := 1 + 2\n";
        let a = parse(src).program;
        let b = parse(src).program;
        assert_eq!(Fingerprint::of_program(&a), Fingerprint::of_program(&b));
    }

    #[test]
    fn fingerprint_differs_for_different_semantics() {
        let a = parse("x := 1 + 2\n").program;
        let b = parse("x := 1 - 2\n").program;
        assert_ne!(Fingerprint::of_program(&a), Fingerprint::of_program(&b));
    }

    #[test]
    fn significant_token_sequence_strips_whitespace_and_newlines() {
        let a = significant_token_sequence("x := 1 + 2\n");
        let b = significant_token_sequence("  x   :=  1+2 \n");
        assert_eq!(a, b);
    }

    #[test]
    fn trailing_comma_normalized() {
        let a = normalize_trailing_commas(&significant_token_sequence("f(a, b,)\n"));
        let b = normalize_trailing_commas(&significant_token_sequence("f(a, b)\n"));
        let c =
            normalize_trailing_commas(&significant_token_sequence("match x { 1 => a, _ => b }\n"));
        let d =
            normalize_trailing_commas(&significant_token_sequence("match x { 1 => a, _ => b, }\n"));
        assert_eq!(a, b);
        assert_eq!(c, d);
    }

    #[test]
    fn significant_token_sequence_differs_on_operator_change() {
        let a = significant_token_sequence("x := 1 + 2\n");
        let b = significant_token_sequence("x := 1 - 2\n");
        assert_ne!(a, b);
    }

    #[test]
    fn extract_comments_finds_line_block_and_doc() {
        let src = "// line\nx := 1 /* block */ + 2\n/// doc\n";
        let cs = extract_comments(src);
        assert_eq!(cs, vec!["// line", "/* block */", "/// doc"]);
    }
}
