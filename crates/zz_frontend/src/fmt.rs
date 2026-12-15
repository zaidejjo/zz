//! ZZ source code formatter.
//!
//! Produces reformatted source text from the AST according to ZZ style
//! conventions.  This module has **no** dependency on `tower-lsp` or
//! any other LSP crate, so it can be used by the CLI (`zz fmt`) as
//! well as the LSP server.

use crate::ast::*;

/// Configuration for the formatter.
#[derive(Debug, Clone)]
pub struct FormatConfig {
    /// Number of spaces per indentation level.
    pub indent_width: usize,
}

impl Default for FormatConfig {
    fn default() -> Self {
        Self { indent_width: 4 }
    }
}

/// Format a ZZ program and return the reformatted source as a single string.
pub fn format_program(program: &Program, source: &str, config: &FormatConfig) -> String {
    let mut ctx = FmtCtx {
        config,
        indent: 0,
        out: String::new(),
    };
    ctx.fmt_program(program, source);
    ctx.out
}

/// Returns true when `source` is already well-formatted.
pub fn is_formatted(program: &Program, source: &str, config: &FormatConfig) -> bool {
    format_program(program, source, config) == source
}

struct FmtCtx<'a> {
    config: &'a FormatConfig,
    indent: usize,
    out: String,
}

impl<'a> FmtCtx<'a> {
    fn write_indent(&mut self) {
        let width = self.indent * self.config.indent_width;
        self.out.push_str(&" ".repeat(width));
    }

    fn write_line(&mut self) {
        self.out.push('\n');
    }

    fn write_str(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn fmt_program(&mut self, program: &Program, source: &str) {
        for (i, stmt) in program.stmts.iter().enumerate() {
            if i > 0 {
                self.write_line();
                self.write_line(); // blank line between top-level items
            }
            self.fmt_stmt(stmt, source);
        }
        // Ensure trailing newline.
        if !self.out.ends_with('\n') {
            self.write_line();
        }
    }

    fn fmt_stmt(&mut self, stmt: &Stmt, source: &str) {
        match stmt {
            Stmt::Func {
                name,
                generics,
                params,
                ret,
                body,
                pub_,
                decorators,
                ..
            } => {
                for dec in decorators {
                    self.write_indent();
                    self.write_str("@");
                    self.write_str(&dec.path.join("."));
                    if !dec.args.is_empty() || !dec.named.is_empty() {
                        self.write_str("(");
                        for (i, arg) in dec.args.iter().enumerate() {
                            if i > 0 {
                                self.write_str(", ");
                            }
                            self.fmt_expr(arg, source);
                        }
                        for (i, (aname, arg)) in dec.named.iter().enumerate() {
                            if i > 0 || !dec.args.is_empty() {
                                self.write_str(", ");
                            }
                            self.write_str(&aname.name);
                            self.write_str(": ");
                            self.fmt_expr(arg, source);
                        }
                        self.write_str(")");
                    }
                    self.write_line();
                }
                self.write_indent();
                if *pub_ {
                    self.write_str("pub ");
                }
                self.write_str("func ");
                self.write_str(&name.join("."));
                if !generics.is_empty() {
                    self.write_str("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.write_str(", ");
                        }
                        self.write_str(&g.name.name);
                        if !g.bounds.is_empty() {
                            self.write_str(": ");
                            for (j, b) in g.bounds.iter().enumerate() {
                                if j > 0 {
                                    self.write_str(" + ");
                                }
                                self.write_str(b.name());
                            }
                        }
                    }
                    self.write_str(">");
                }
                self.write_str("(");
                self.fmt_params(params, source);
                self.write_str(")");
                if let Some(ret_ty) = ret {
                    self.write_str(" -> ");
                    self.fmt_ty(ret_ty, source);
                }
                self.write_str(" ");
                self.fmt_block(body, source);
            }
            Stmt::Struct {
                name,
                generics,
                fields,
                pub_,
                ..
            } => {
                self.write_indent();
                if *pub_ {
                    self.write_str("pub ");
                }
                self.write_str("struct ");
                self.write_str(&name.join("."));
                if !generics.is_empty() {
                    self.write_str("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.write_str(", ");
                        }
                        self.write_str(&g.name);
                    }
                    self.write_str(">");
                }
                self.write_str(" {");
                if fields.is_empty() {
                    self.write_str("}");
                } else {
                    self.write_line();
                    for (fname, fty) in fields {
                        self.write_indent();
                        // Embedded (anonymous) fields print in short form:
                        // `Base,` instead of `Base: Base,`.
                        let embedded = matches!(&fty.kind, TyKind::Named(full, args)
                            if args.is_empty()
                                && full.rsplit('.').next().unwrap_or(full) == fname.name);
                        if embedded {
                            self.write_str(&fname.name);
                        } else {
                            self.write_str(&fname.name);
                            self.write_str(": ");
                            self.fmt_ty(fty, source);
                        }
                        self.write_str(",");
                        self.write_line();
                    }
                    self.write_indent();
                    self.write_str("}");
                }
            }
            Stmt::TypeAlias {
                name,
                generics,
                target,
                pub_,
                ..
            } => {
                self.write_indent();
                if *pub_ {
                    self.write_str("pub ");
                }
                self.write_str("type ");
                self.write_str(&name.join("."));
                if !generics.is_empty() {
                    self.write_str("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.write_str(", ");
                        }
                        self.write_str(&g.name);
                    }
                    self.write_str(">");
                }
                self.write_str(" = ");
                self.fmt_ty(target, source);
            }
            Stmt::Enum {
                name,
                generics,
                variants,
                pub_,
                variable,
                ..
            } => {
                self.write_indent();
                if *pub_ {
                    self.write_str("pub ");
                }
                self.write_str("enum ");
                self.write_str(&name.join("."));
                if !generics.is_empty() {
                    self.write_str("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.write_str(", ");
                        }
                        self.write_str(&g.name);
                    }
                    self.write_str(">");
                }
                if *variable {
                    self.write_str("..");
                }
                self.write_str(" {");
                if variants.is_empty() {
                    self.write_str("}");
                } else {
                    self.write_line();
                    for (vname, payload) in variants {
                        self.write_indent();
                        self.write_str(&vname.name);
                        if let Some(pty) = payload {
                            self.write_str("(");
                            self.fmt_ty(pty, source);
                            self.write_str(")");
                        }
                        self.write_str(",");
                        self.write_line();
                    }
                    self.write_indent();
                    self.write_str("}");
                }
            }
            Stmt::Decl {
                ty,
                name,
                value,
                pub_,
                is_const,
                is_state,
                ..
            } => {
                self.write_indent();
                if *pub_ {
                    self.write_str("pub ");
                }
                if *is_state {
                    self.write_str("state ");
                }
                if *is_const {
                    self.write_str("const ");
                }
                if let Some(ty) = ty {
                    self.write_str(&name.name);
                    self.write_str(": ");
                    self.fmt_ty(ty, source);
                    self.write_str(" = ");
                } else if *is_const {
                    // `const x = expr` uses `=` even without a type annotation.
                    self.write_str(&name.name);
                    self.write_str(" = ");
                } else {
                    self.write_str(&name.name);
                    self.write_str(" := ");
                }
                self.fmt_expr(value, source);
            }
            Stmt::Import {
                path,
                alias,
                items,
                pub_,
                ..
            } => {
                self.write_indent();
                if *pub_ {
                    self.write_str("pub ");
                }
                self.write_str("import ");
                self.write_str(&path.join("."));
                if let Some(a) = alias {
                    self.write_str(" as ");
                    self.write_str(a);
                }
                if !items.is_empty() {
                    self.write_str("(");
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            self.write_str(", ");
                        }
                        match item {
                            crate::ast::stmt::ImportItem::Wildcard { .. } => {
                                self.write_str("*");
                            }
                            crate::ast::stmt::ImportItem::Named { name, alias, .. } => {
                                self.write_str(name);
                                if let Some(a) = alias {
                                    self.write_str(" as ");
                                    self.write_str(a);
                                }
                            }
                        }
                    }
                    self.write_str(")");
                }
            }
            Stmt::Return { value, .. } => {
                self.write_indent();
                self.write_str("return");
                if let Some(v) = value {
                    self.write_str(" ");
                    self.fmt_expr(v, source);
                }
            }
            Stmt::For {
                vars, iter, body, ..
            } => {
                self.write_indent();
                self.write_str("for ");
                for (i, v) in vars.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.write_str(&v.name);
                }
                self.write_str(" in ");
                self.fmt_expr(iter, source);
                self.write_str(" ");
                self.fmt_block(body, source);
            }
            Stmt::Break { .. } => {
                self.write_indent();
                self.write_str("break");
            }
            Stmt::Continue { .. } => {
                self.write_indent();
                self.write_str("continue");
            }
            Stmt::Defer { expr, .. } => {
                self.write_indent();
                self.write_str("defer ");
                self.fmt_expr(expr, source);
            }
            Stmt::Atomic { body, .. } => {
                self.write_indent();
                self.write_str("atomic ");
                self.fmt_block(body, source);
            }
            Stmt::Assign { target, value, .. } => {
                self.write_indent();
                self.fmt_expr(target, source);
                self.write_str(" = ");
                self.fmt_expr(value, source);
            }
            Stmt::CompoundAssign {
                target, op, value, ..
            } => {
                self.write_indent();
                self.fmt_expr(target, source);
                self.write_str(" ");
                self.write_str(op.symbol());
                self.write_str("= ");
                self.fmt_expr(value, source);
            }
            Stmt::Destructure { pat, value, .. } => {
                self.write_indent();
                self.fmt_pattern(pat, source);
                self.write_str(" := ");
                self.fmt_expr(value, source);
            }
            Stmt::Impl {
                name,
                generics,
                methods,
                pub_,
                trait_name,
                ..
            } => {
                self.write_indent();
                if *pub_ {
                    self.write_str("pub ");
                }
                self.write_str("impl ");
                // `impl Trait for Type` prints the trait before the `for`;
                // inherent impls print just the type.
                if let Some(t) = trait_name {
                    self.write_str(&t.join("."));
                    self.write_str(" for ");
                }
                self.write_str(&name.join("."));
                if !generics.is_empty() {
                    self.write_str("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.write_str(", ");
                        }
                        self.write_str(&g.name);
                    }
                    self.write_str(">");
                }
                self.write_str(" {");
                if methods.is_empty() {
                    self.write_str("}");
                } else {
                    self.write_line();
                    self.indent += 1;
                    for (i, m) in methods.iter().enumerate() {
                        if i > 0 {
                            self.write_line();
                        }
                        self.fmt_stmt(m, source);
                    }
                    self.indent -= 1;
                    self.write_line();
                    self.write_indent();
                    self.write_str("}");
                }
            }
            Stmt::Trait {
                name,
                methods,
                pub_,
                ..
            } => {
                self.write_indent();
                if *pub_ {
                    self.write_str("pub ");
                }
                self.write_str("trait ");
                self.write_str(&name.join("."));
                self.write_str(" {");
                if methods.is_empty() {
                    self.write_str("}");
                } else {
                    self.write_line();
                    self.indent += 1;
                    for (i, m) in methods.iter().enumerate() {
                        if i > 0 {
                            self.write_line();
                        }
                        self.write_indent();
                        self.write_str("func ");
                        self.write_str(&m.name);
                        self.write_str("(");
                        self.fmt_params(&m.params, source);
                        self.write_str(")");
                        if let Some(ret) = &m.ret {
                            self.write_str(" -> ");
                            self.fmt_ty(ret, source);
                        }
                    }
                    self.indent -= 1;
                    self.write_line();
                    self.write_indent();
                    self.write_str("}");
                }
            }
            Stmt::Expr(e) => {
                self.write_indent();
                self.fmt_expr(e, source);
            }
            Stmt::ExternBlock { abi, items, .. } => {
                self.write_indent();
                self.write_str("extern \"");
                self.write_str(abi);
                self.write_str("\" {");
                if items.is_empty() {
                    self.write_str("}");
                } else {
                    self.write_line();
                    self.indent += 1;
                    for item in items {
                        self.write_indent();
                        self.write_str("func ");
                        self.write_str(&item.name.name);
                        self.write_str("(");
                        self.fmt_params(&item.params, source);
                        self.write_str(")");
                        if let Some(ret) = &item.ret {
                            self.write_str(" -> ");
                            self.fmt_ty(ret, source);
                        }
                        if let Some(sym) = &item.c_symbol {
                            self.write_str(" = \"");
                            self.write_str(sym);
                            self.write_str("\"");
                        }
                        self.write_line();
                    }
                    self.indent -= 1;
                    self.write_indent();
                    self.write_str("}");
                }
            }
            Stmt::Link { lib, .. } => {
                self.write_indent();
                self.write_str("@link(\"");
                self.write_str(lib);
                self.write_str("\")");
            }
        }
    }

    fn fmt_block(&mut self, block: &Block, _source: &str) {
        if block.stmts.is_empty() {
            self.write_str("{}");
            return;
        }
        self.write_str("{");
        self.indent += 1;
        self.write_line();
        for (i, stmt) in block.stmts.iter().enumerate() {
            if i > 0 {
                self.write_line();
            }
            self.fmt_stmt(stmt, _source);
        }
        self.indent -= 1;
        self.write_line();
        self.write_indent();
        self.write_str("}");
    }

    fn fmt_params(&mut self, params: &[Param], source: &str) {
        for (i, param) in params.iter().enumerate() {
            if i > 0 {
                self.write_str(", ");
            }
            self.write_str(&param.name.name);
            if let Some(ty) = &param.ty {
                self.write_str(": ");
                self.fmt_ty(ty, source);
            }
        }
    }

    fn fmt_ty(&mut self, ty: &Ty, _source: &str) {
        match &ty.kind {
            TyKind::Int => self.write_str("int"),
            TyKind::Float => self.write_str("float"),
            TyKind::Bool => self.write_str("bool"),
            TyKind::Str => self.write_str("str"),
            TyKind::Unit => self.write_str("()"),
            TyKind::Void => self.write_str("void"),
            TyKind::Ptr { mutable, inner } => {
                self.write_str(if *mutable { "*mut " } else { "*const " });
                self.fmt_ty(inner, _source);
            }
            TyKind::Named(name, generics) => {
                self.write_str(name);
                if !generics.is_empty() {
                    self.write_str("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.write_str(", ");
                        }
                        self.fmt_ty(g, _source);
                    }
                    self.write_str(">");
                }
            }
            TyKind::Array(inner) => {
                self.fmt_ty(inner, _source);
                self.write_str("[]");
            }
            TyKind::Dict(key, val) => {
                self.write_str("{");
                self.fmt_ty(key, _source);
                self.write_str(": ");
                self.fmt_ty(val, _source);
                self.write_str("}");
            }
            TyKind::Option(inner) => {
                self.fmt_ty(inner, _source);
                self.write_str("?");
            }
            TyKind::Result(ok, err) => {
                self.fmt_ty(ok, _source);
                self.write_str("!");
                self.fmt_ty(err, _source);
            }
            TyKind::Tuple(elems) => {
                self.write_str("(");
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.fmt_ty(e, _source);
                }
                self.write_str(")");
            }
            TyKind::Func(params, ret) => {
                self.write_str("func(");
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.fmt_ty(p, _source);
                }
                self.write_str(") -> ");
                self.fmt_ty(ret, _source);
            }
            TyKind::Union(variants) => {
                for (i, v) in variants.iter().enumerate() {
                    if i > 0 {
                        self.write_str(" | ");
                    }
                    self.fmt_ty(v, _source);
                }
            }
        }
    }

    fn fmt_expr(&mut self, expr: &Expr, source: &str) {
        match expr {
            Expr::Int { value, .. } => self.write_str(&value.to_string()),
            Expr::Float { value, .. } => self.write_str(&value.to_string()),
            Expr::Str { value, .. } => {
                self.write_str("\"");
                self.write_str(&escape_braces(value));
                self.write_str("\"");
            }
            Expr::Bool { value, .. } => {
                self.write_str(if *value { "true" } else { "false" });
            }
            Expr::Ident { name, .. } => self.write_str(name),
            Expr::Path { parts, .. } => self.write_str(&parts.join(".")),
            Expr::Unary { op, expr, .. } => {
                self.write_str(unop_str(*op));
                self.fmt_expr(expr, source);
            }
            Expr::Is { expr, ty, .. } => {
                self.fmt_expr(expr, source);
                self.write_str(" is ");
                self.fmt_ty(ty, source);
            }
            Expr::Binary {
                op, left, right, ..
            } => {
                self.fmt_expr(left, source);
                self.write_str(" ");
                self.write_str(binop_str(*op));
                self.write_str(" ");
                self.fmt_expr(right, source);
            }
            Expr::Call {
                callee,
                args,
                named,
                ..
            } => {
                self.fmt_expr(callee, source);
                self.write_str("(");
                for (i, arg) in args.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.fmt_expr(arg, source);
                }
                for (i, (name, arg)) in named.iter().enumerate() {
                    if i > 0 || !args.is_empty() {
                        self.write_str(", ");
                    }
                    self.write_str(&name.name);
                    self.write_str(": ");
                    self.fmt_expr(arg, source);
                }
                self.write_str(")");
            }
            Expr::If {
                cond, then, els, ..
            } => {
                self.write_str("if ");
                self.fmt_expr(cond, source);
                self.write_str(" ");
                self.fmt_block(then, source);
                if let Some(e) = els {
                    self.write_str(" else ");
                    self.fmt_expr(e, source);
                }
            }
            Expr::While { cond, body, .. } => {
                self.write_str("while ");
                self.fmt_expr(cond, source);
                self.write_str(" ");
                self.fmt_block(body, source);
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                self.write_str("match ");
                self.fmt_expr(scrutinee, source);
                self.write_str(" {");
                self.indent += 1;
                self.write_line();
                for arm in arms {
                    self.write_indent();
                    self.fmt_pattern(&arm.pat, source);
                    self.write_str(" => ");
                    self.fmt_expr(&arm.body, source);
                    self.write_line();
                }
                self.indent -= 1;
                self.write_indent();
                self.write_str("}");
            }
            Expr::Block(b) => self.fmt_block(b, source),
            Expr::Array { elems, .. } => {
                self.write_str("[");
                for (i, e) in elems.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.fmt_expr(e, source);
                }
                self.write_str("]");
            }
            Expr::Dict { entries, .. } => {
                self.write_str("{");
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.fmt_expr(k, source);
                    self.write_str(": ");
                    self.fmt_expr(v, source);
                }
                self.write_str("}");
            }
            Expr::Field { obj, name, .. } => {
                self.fmt_expr(obj, source);
                self.write_str(".");
                self.write_str(name);
            }
            Expr::Index { obj, index, .. } => {
                self.fmt_expr(obj, source);
                self.write_str("[");
                self.fmt_expr(index, source);
                self.write_str("]");
            }
            Expr::Slice {
                obj, start, end, ..
            } => {
                self.fmt_expr(obj, source);
                self.write_str("[");
                if let Some(s) = start {
                    self.fmt_expr(s, source);
                }
                self.write_str(":");
                if let Some(e) = end {
                    self.fmt_expr(e, source);
                }
                self.write_str("]");
            }
            Expr::Range { start, end, .. } => {
                self.fmt_expr(start, source);
                self.write_str("..");
                self.fmt_expr(end, source);
            }
            Expr::Try {
                expr,
                span,
                node_id: _,
            } => {
                let is_prefix = source
                    .get(span.start as usize..)
                    .is_some_and(|s| s.starts_with("try ") || s.starts_with("try("));
                if is_prefix {
                    self.write_str("try ");
                    self.fmt_expr(expr, source);
                } else {
                    self.fmt_expr(expr, source);
                    self.write_str("?");
                }
            }
            Expr::Fmt { parts, .. } => {
                self.write_str("\"");
                for part in parts {
                    match part {
                        FmtPart::Text(t) => self.write_str(&escape_braces(t)),
                        FmtPart::Expr(e, spec) => {
                            self.write_str("{");
                            self.fmt_expr(e, source);
                            if let Some(s) = spec {
                                self.write_str(":");
                                self.write_str(s);
                            }
                            self.write_str("}");
                        }
                    }
                }
                self.write_str("\"");
            }
            Expr::Paren { expr, .. } => {
                self.write_str("(");
                self.fmt_expr(expr, source);
                self.write_str(")");
            }
            Expr::StructInit { name, fields, .. } => {
                self.write_str(name);
                self.write_str("{ ");
                for (i, (fname, fval)) in fields.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    // Embedded shorthand: `Base{...}` instead of
                    // `Base: Base{...}`.
                    let shorthand = matches!(fval, Expr::StructInit { name: inner, .. }
                        if inner.rsplit('.').next().unwrap_or(inner.as_str()) == fname.as_str());
                    if !shorthand {
                        self.write_str(fname);
                        self.write_str(": ");
                    }
                    self.fmt_expr(fval, source);
                }
                self.write_str(" }");
            }
            Expr::ListComp {
                body,
                var,
                iter,
                filter,
                ..
            } => {
                self.write_str("[");
                self.fmt_expr(body, source);
                self.write_str(" for ");
                self.write_str(&var.name);
                self.write_str(" in ");
                self.fmt_expr(iter, source);
                if let Some(f) = filter {
                    self.write_str(" if ");
                    self.fmt_expr(f, source);
                }
                self.write_str("]");
            }
            Expr::Closure {
                params,
                ret_ty,
                body,
                ..
            } => {
                self.write_str("|");
                self.fmt_params(params, source);
                self.write_str("|");
                if let Some(rt) = ret_ty {
                    self.write_str(" -> ");
                    self.fmt_ty(rt, source);
                }
                self.write_str(" ");
                self.fmt_expr(body, source);
            }
            Expr::Variant { name, arg, .. } => {
                self.write_str(".");
                self.write_str(name);
                if let Some(a) = arg {
                    self.write_str("(");
                    self.fmt_expr(a, source);
                    self.write_str(")");
                }
            }
            Expr::Break { .. } => self.write_str("break"),
            Expr::Continue { .. } => self.write_str("continue"),
            Expr::IfLet {
                pat,
                value,
                then,
                els,
                ..
            } => {
                self.write_str("if let ");
                self.fmt_pattern(pat, source);
                self.write_str(" = ");
                self.fmt_expr(value, source);
                self.write_str(" ");
                self.fmt_block(then, source);
                if let Some(e) = els {
                    self.write_str(" else ");
                    self.fmt_expr(e, source);
                }
            }
            Expr::Tuple { items, .. } => {
                self.write_str("(");
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.fmt_expr(item, source);
                }
                self.write_str(")");
            }
        }
    }

    #[allow(clippy::only_used_in_recursion)]
    fn fmt_pattern(&mut self, pat: &Pattern, source: &str) {
        match pat {
            Pattern::Wildcard { .. } => self.write_str("_"),
            Pattern::Binding { name, node_id: _ } => self.write_str(&name.name),
            Pattern::Literal { value, .. } => match value {
                Lit::Int(v) => self.write_str(&v.to_string()),
                Lit::Float(v) => self.write_str(&v.to_string()),
                Lit::Str(v) => {
                    self.write_str("\"");
                    self.write_str(&escape_braces(v));
                    self.write_str("\"");
                }
                Lit::Bool(v) => {
                    self.write_str(if *v { "true" } else { "false" });
                }
            },
            Pattern::Variant { name, arg, .. } => {
                self.write_str(".");
                self.write_str(name);
                if let Some(a) = arg {
                    self.write_str("(");
                    self.fmt_pattern(a, source);
                    self.write_str(")");
                }
            }
            Pattern::Tuple {
                pats,
                span,
                node_id: _,
            } => {
                // Bare destructuring (`a, b := ...`) has no parens in
                // source; adding them would change the significant-token
                // stream, which formatting must preserve. The span covers
                // the parens exactly when they were written.
                let paren = source.as_bytes().get(span.start as usize) == Some(&b'(');
                if paren {
                    self.write_str("(");
                }
                for (i, p) in pats.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }
                    self.fmt_pattern(p, source);
                }
                if paren {
                    self.write_str(")");
                }
            }
            Pattern::Or { pats, .. } => {
                for (i, p) in pats.iter().enumerate() {
                    if i > 0 {
                        self.write_str(" | ");
                    }
                    self.fmt_pattern(p, source);
                }
            }
        }
    }
}

fn unop_str(op: UnOp) -> &'static str {
    match op {
        UnOp::Neg => "-",
        UnOp::Pos => "+",
        UnOp::Not => "!",
        UnOp::BitNot => "~",
    }
}

fn binop_str(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Rem => "%",
        BinOp::Pow => "**",
        BinOp::Eq => "==",
        BinOp::Ne => "!=",
        BinOp::Lt => "<",
        BinOp::Gt => ">",
        BinOp::Le => "<=",
        BinOp::Ge => ">=",
        BinOp::And => "&&",
        BinOp::Or => "||",
        BinOp::Elvis => "?:",
        BinOp::BitAnd => "&",
        BinOp::BitOr => "|",
        BinOp::BitXor => "^",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
    }
}

/// Escape literal braces for string output: a decoded `{` / `}` must print
/// as `{{` / `}}` so the result re-parses to the same value instead of
/// opening an interpolation.
fn escape_braces(s: &str) -> String {
    if !s.contains(['{', '}']) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '{' => out.push_str("{{"),
            '}' => out.push_str("}}"),
            _ => out.push(c),
        }
    }
    out
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;

    fn fmt(source: &str) -> String {
        let parsed = parse(source);
        format_program(&parsed.program, source, &FormatConfig::default())
    }

    #[test]
    fn format_func_decl() {
        let src = "func add(a:int,b:int)->int{return a+b}";
        let out = fmt(src);
        assert!(out.contains("func add("));
        assert!(out.contains("-> int"));
        assert!(out.contains("return a + b"));
    }

    #[test]
    fn format_bitwise_ops() {
        let src = "x:=a&b|c^d<<e>>f";
        let out = fmt(src);
        assert!(out.contains("a & b | c ^ d << e >> f"), "got: {out}");
        let src = "y:=~a";
        let out = fmt(src);
        assert!(out.contains("~a"), "got: {out}");
    }

    #[test]
    fn format_struct() {
        let src = "struct Point{x:int,y:int}";
        let out = fmt(src);
        assert!(out.contains("struct Point {"));
        assert!(out.contains("x: int,"));
        assert!(out.contains("y: int,"));
    }

    #[test]
    fn format_let_binding() {
        let src = "x:=1+2";
        let out = fmt(src);
        assert!(out.contains("x := 1 + 2"));
    }

    #[test]
    fn format_import() {
        let src = "import std.str as s";
        let out = fmt(src);
        assert!(out.contains("import std.str as s"));
    }

    #[test]
    fn format_nested_indentation() {
        let src = "func f() -> int { if true { return 1 } return 0 }";
        let out = fmt(src);
        assert!(out.contains("    if true {"));
        assert!(out.contains("        return 1"));
    }

    #[test]
    fn format_for_loop() {
        let src = "for x in items { print(x) }";
        let out = fmt(src);
        assert!(out.contains("for x in items {"));
        assert!(out.contains("print(x)"));
    }

    #[test]
    fn format_return_with_value() {
        let src = "return 42";
        let out = fmt(src);
        assert!(out.contains("return 42"));
    }

    #[test]
    fn format_empty_block() {
        let src = "func f() {}";
        let out = fmt(src);
        assert!(out.contains("func f() {}"));
    }

    #[test]
    fn format_binary_precedence() {
        let src = "x:=1+2*3";
        let out = fmt(src);
        assert!(out.contains("1 + 2 * 3"));
    }

    #[test]
    fn format_if_else() {
        let src = "if x > 0{x} else {-x}";
        let out = fmt(src);
        assert!(out.contains("if x > 0 {"));
        assert!(out.contains("} else {"));
    }

    #[test]
    fn format_brace_escapes_roundtrip() {
        // Literal `{` / `}` must print doubled so re-parsing yields the
        // same value instead of opening an interpolation.
        let out = fmt("x := \"{{name}}\"\n");
        assert!(out.contains("\"{{name}}\""), "got: {out}");
        let out = fmt("x := \"{{{y}}}\"\n");
        assert!(out.contains("\"{{{y}}}\""), "got: {out}");
        // Re-parse stability: formatting twice is idempotent.
        let once = fmt("x := \"a{{b}}c\"\n");
        let parsed = parse(&once);
        let twice = format_program(&parsed.program, &once, &FormatConfig::default());
        assert_eq!(once, twice, "fmt not idempotent: {once:?} vs {twice:?}");
    }

    #[test]
    fn is_formatted_true_for_well_formatted() {
        let src = "x := 1\n";
        let parsed = parse(src);
        assert!(is_formatted(&parsed.program, src, &FormatConfig::default()));
    }

    #[test]
    fn is_formatted_false_for_unformatted() {
        let src = "x:=1";
        let parsed = parse(src);
        assert!(!is_formatted(
            &parsed.program,
            src,
            &FormatConfig::default()
        ));
    }
}
