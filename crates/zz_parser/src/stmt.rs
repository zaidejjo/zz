//! Statement parsing.

use zz_diag::{error_at, FixIt};
use zz_lexer::token::TokenKind;
use zz_span_ast::ast::{
    BinOp, Block, Decorator, ExternFunc, Ident, ImportItem, Param, Pattern, Stmt, TraitBound,
    TyKind, TypeParam,
};
use zz_span_ast::Span;

use super::Parser;

/// Built-in operator bounds the parser can suggest by prefix fallback when a
/// user mistypes one (e.g. `Number` → `Num`).
const BUILTIN_BOUNDS: &[&str] = &["Num", "Ord", "Eq", "Display"];

impl<'a> Parser<'a> {
    // --- statements -------------------------------------------------------

    pub(crate) fn parse_stmt_list(&mut self, term: TokenKind) -> Vec<Stmt> {
        // Top-level list pre-sizes from the token stream (~1 stmt per ~10
        // tokens); nested blocks stay small — sizing every block from the
        // whole stream would over-reserve gigabytes on large files.
        let cap = if self.block_depth == 0 {
            self.toks.len() / 10 + 4
        } else {
            4
        };
        let mut stmts = Vec::with_capacity(cap);
        loop {
            self.skip_stmt_ends();
            if self.at(term) || self.at(TokenKind::Eof) {
                break;
            }
            // Stray closing bracket with no opener in this list: tell the
            // user to remove it and skip it so parsing continues.
            if self.at_close() {
                self.error_stray_close(self.peek_kind());
                continue;
            }
            let errors_before = self.errors.len();
            let pos_before = self.pos;
            let stmt = self.parse_stmt();
            if self.errors.len() > errors_before {
                // parse_stmt already reported the error. Do not skip to stmt
                // end here: skip_to_stmt_end can eat enclosing close brackets
                // (e.g. a match's `}`) and terminate the enclosing block early,
                // which hides the root error and cascades into unrelated
                // statements. The next loop iteration parses from the current
                // position; the pos_before guard below prevents infinite loops.
            } else if self.pos == pos_before {
                // No progress and no error: force forward to avoid a loop.
                self.advance();
            } else if !self.at(TokenKind::StmtEnd) && !self.at(term) && !self.at(TokenKind::Eof) {
                // A stray closing bracket after a complete statement (e.g.
                // the second `)` in `f(a))`): remove it, don't end the file.
                if self.at_close() {
                    self.error_stray_close(self.peek_kind());
                } else {
                    // Two statements with no terminator between them.
                    self.error_here(format!(
                        "expected end of statement, found {}",
                        self.peek_kind().describe()
                    ));
                    // Do NOT skip to stmt end here: inside `{ }` newlines are
                    // trivia, so skip_to_stmt_end would swallow everything up
                    // to the closing `}`, hiding the root error. The
                    // pos_before guard above advances past the offending
                    // token to avoid an infinite loop.
                }
            }
            stmts.push(stmt);
        }
        stmts
    }

    pub(crate) fn parse_stmt(&mut self) -> Stmt {
        match self.peek_kind() {
            TokenKind::Pub => {
                let pub_tok = self.advance();
                // `pub` must be followed by func, struct, import, or a declaration.
                let stmt = match self.peek_kind() {
                    TokenKind::Func => self.parse_func(true),
                    TokenKind::Struct => self.parse_struct(true),
                    TokenKind::Impl => {
                        // `pub impl` is not allowed: impl methods are always
                        // public. Recover by treating the impl as non-pub.
                        self.error_here(
                            "cannot use `pub` on `impl`\n\
                             hint: impl methods are always public, remove the `pub` keyword",
                        );
                        self.parse_impl(false)
                    }
                    TokenKind::Import => self.parse_import(true),
                    TokenKind::Trait => self.parse_trait(true),
                    // `pub type X = ...` — contextual alias (see parse_stmt).
                    TokenKind::Ident if self.at_type_alias_start() => self.parse_type_alias(true),
                    // `pub enum X { ... }` — contextual enum (see parse_stmt).
                    TokenKind::Ident if self.at_enum_start() => self.parse_enum(true),
                    // `pub const x = expr` / `pub const x: type = expr`
                    TokenKind::Const => self.parse_const_decl(true),
                    // `pub state NAME := expr` / `pub state NAME: T = expr`
                    TokenKind::Ident if self.peek().text == "state" => self.parse_state_decl(true),
                    // `pub x := expr` or `pub x: type = expr`
                    TokenKind::Ident if self.peek_kind_at(1) == TokenKind::ColonEq => {
                        self.parse_short_decl(true, false)
                    }
                    TokenKind::Ident => {
                        // Try `pub x: type = expr`
                        let save_pos = self.pos;
                        let save_errs = self.errors.len();
                        if let Some(decl) = self.try_parse_explicit_decl(true, false) {
                            decl
                        } else {
                            self.pos = save_pos;
                            self.errors.truncate(save_errs);
                            self.error_here(
                                "expected `func`, `struct`, `import`, or declaration after `pub`",
                            );
                            // Recover by parsing the next statement as if `pub` wasn't there.
                            self.parse_stmt()
                        }
                    }
                    // `pub @dec func ...` — decorators after `pub`.
                    TokenKind::At => {
                        if self.is_link_directive() {
                            self.error_here("cannot use `pub` on `@link`");
                            self.parse_link()
                        } else {
                            self.parse_decorated_func(true)
                        }
                    }
                    _ => {
                        self.error_here(
                            "expected `func`, `struct`, `impl`, `import`, decorator, or declaration after `pub`",
                        );
                        self.parse_stmt()
                    }
                };
                pub_started(stmt, pub_tok.span)
            }
            TokenKind::Import => self.parse_import(false),
            TokenKind::Func => self.parse_func(false),
            // `type X = ...` — contextual type alias. `type` stays a plain
            // identifier everywhere else (`json.type(x)`, `type := 1` keep
            // working); only `type` + name + `=`/`<>` declares an alias.
            TokenKind::Ident if self.at_type_alias_start() => self.parse_type_alias(false),
            // `enum X { ... }` — contextual user enum. Same rule as
            // aliases: `enum` stays a plain identifier everywhere else.
            TokenKind::Ident if self.at_enum_start() => self.parse_enum(false),
            TokenKind::Return => {
                let ret_tok = self.advance();
                let value = if self.at(TokenKind::StmtEnd)
                    || self.at(TokenKind::Eof)
                    || self.at(TokenKind::RBrace)
                {
                    None
                } else {
                    Some(self.parse_expr())
                };
                let span = ret_tok
                    .span
                    .join(value.as_ref().map(|e| e.span()).unwrap_or(ret_tok.span));
                Stmt::Return {
                    value,
                    span,
                    node_id: self.node_id(),
                }
            }
            // `x := expr` — short declaration with inference.
            TokenKind::Ident if self.peek_kind_at(1) == TokenKind::ColonEq => {
                self.parse_short_decl(false, false)
            }
            // `a, b := expr` — bare tuple destructuring declaration
            // (no parens). Same AST as `(a, b) := expr`.
            TokenKind::Ident if self.at_bare_destructure() => self.parse_bare_destructure_decl(),
            // `const x = expr` / `const x: type = expr` — immutable binding.
            TokenKind::Const => self.parse_const_decl(false),
            // `state NAME := expr` / `state NAME: T = expr` — contextual
            // keyword: only a declaration when followed by an identifier;
            // `state` stays a plain identifier everywhere else.
            TokenKind::Ident if self.peek().text == "state" => self.parse_state_decl(false),
            // `atomic { ... }` — contextual keyword at statement start +
            // `{`. Executes the body under the state lock. `atomic` may be
            // followed by statement-end tokens (newline/semicolon) before
            // `{`, e.g. `atomic\n{ ... }`.
            TokenKind::Ident if self.peek().text == "atomic" && self.atomic_followed_by_block() => {
                // Skip any StmtEnds between `atomic` and `{`.
                while self.at(TokenKind::StmtEnd) {
                    self.advance();
                }
                self.parse_atomic()
            }
            // `(a, b) := expr` — tuple destructuring declaration.
            // Disambiguated from a tuple-expression tail (`(a, a + 1)`)
            // by the trailing `:=`: only a `)` closed paren list followed
            // by `:=` is a destructure (#367). Bare `(a, b)` without `:=`
            // parses as `Stmt::Expr(Tuple)` below.
            TokenKind::LParen
                if self.peek_kind_at(1) == TokenKind::Ident
                    && self.peek_kind_at(2) == TokenKind::Comma
                    && self.at_paren_destructure() =>
            {
                self.parse_destructure_decl(false)
            }
            TokenKind::Struct => self.parse_struct(false),
            TokenKind::Impl => self.parse_impl(false),
            TokenKind::Trait => self.parse_trait(false),
            TokenKind::At => {
                // Check for `@deprecated trait ...`
                if self.peek_kind_at(1) == TokenKind::Ident
                    && self.peek_kind_at(2) == TokenKind::Trait
                {
                    let at_tok = self.advance(); // consume `@`
                    let dep_tok = self.advance(); // consume `deprecated`
                                                  // Parse the trait
                    let mut stmt = self.parse_trait(false);
                    if let Stmt::Trait {
                        deprecated: dep_slot,
                        ..
                    } = &mut stmt
                    {
                        *dep_slot = Some(at_tok.span.join(dep_tok.span));
                    }
                    return stmt;
                }
                if self.is_link_directive() {
                    self.parse_link()
                } else {
                    self.parse_decorated_stmt(false)
                }
            }
            TokenKind::Extern => self.parse_extern_block(),
            TokenKind::For => self.parse_for(),
            TokenKind::Break => {
                let tok = self.advance();
                Stmt::Break {
                    span: tok.span,
                    node_id: self.node_id(),
                }
            }
            TokenKind::Continue => {
                let tok = self.advance();
                Stmt::Continue {
                    span: tok.span,
                    node_id: self.node_id(),
                }
            }
            TokenKind::Defer => {
                let tok = self.advance();
                let expr = self.parse_expr();
                let span = tok.span.join(expr.span());
                Stmt::Defer {
                    expr: Box::new(expr),
                    span,
                    node_id: self.node_id(),
                }
            }
            // `let x := 5` or `let x = 5` — `let` is not a ZZ keyword; use `:=`
            TokenKind::Ident if self.peek().text == "let" => {
                let let_tok = self.advance();
                // Reserve the error slot so this diagnostic stays first
                // (matching the original push-then-recover order); refine the
                // note below once we know what the user actually wrote.
                let err_idx = self.errors.len();
                self.push_error(
                    error_at(
                        "unexpected `let` — ZZ does not use `let` declarations",
                        let_tok.span,
                    )
                    .with_note("write `x := 5` instead of `let x := 5`")
                    .with_fixit(FixIt::safe(
                        Span::new(let_tok.span.start, let_tok.span.end),
                        "",
                        "remove `let`",
                    )),
                );
                let pos_before = self.pos;
                let stmt = self.parse_stmt();
                if let Some((full, after)) =
                    self.consumed_body_since(let_tok.span.start, pos_before)
                {
                    if let Some(diag) = self.errors.get_mut(err_idx) {
                        diag.notes = vec![format!("write `{after}` instead of `{full}`")];
                    }
                }
                stmt
            }
            // `var x := 5` — `var` is not a ZZ keyword; use `:=`
            TokenKind::Ident if self.peek().text == "var" => {
                let var_tok = self.advance();
                let err_idx = self.errors.len();
                self.push_error(
                    error_at(
                        "unexpected `var` — ZZ does not use `var` declarations",
                        var_tok.span,
                    )
                    .with_note("write `x := 5` instead of `var x := 5`")
                    .with_fixit(FixIt::safe(
                        Span::new(var_tok.span.start, var_tok.span.end),
                        "",
                        "remove `var`",
                    )),
                );
                let pos_before = self.pos;
                let stmt = self.parse_stmt();
                if let Some((full, after)) =
                    self.consumed_body_since(var_tok.span.start, pos_before)
                {
                    if let Some(diag) = self.errors.get_mut(err_idx) {
                        diag.notes = vec![format!("write `{after}` instead of `{full}`")];
                    }
                }
                stmt
            }
            // `end` — ZZ uses `}` to close blocks, not `end`
            TokenKind::Ident if self.peek().text == "end" => {
                let end_tok = self.advance();
                self.push_error(
                    error_at(
                        "unexpected `end` — ZZ uses `}` to close blocks, not `end`",
                        end_tok.span,
                    )
                    .with_note("write `}` instead of `end`")
                    .with_fixit(FixIt::safe(
                        Span::new(end_tok.span.start, end_tok.span.end),
                        "}",
                        "replace `end` with `}`",
                    )),
                );
                self.parse_stmt()
            }
            // `def` / `fn` / `function` are not ZZ keywords; use `func`
            TokenKind::Ident
                if self.peek().text == "def"
                    || self.peek().text == "fn"
                    || self.peek().text == "function" =>
            {
                let kw_tok = self.advance();
                // Look ahead for the real function name so the hint says
                // `func foo(...)` instead of `func def(...)`.
                let suggested_name = if self.at(TokenKind::Ident) {
                    self.peek().text.clone().into_owned()
                } else {
                    kw_tok.text.clone().into_owned()
                };
                self.push_error(
                    error_at(
                        format!(
                            "unexpected `{}` — ZZ does not use `{}` to declare functions",
                            kw_tok.text, kw_tok.text
                        ),
                        kw_tok.span,
                    )
                    .with_note(format!(
                        "write `func {}(...) {{ ... }}` instead",
                        suggested_name
                    ))
                    .with_fixit(FixIt::safe(
                        Span::new(kw_tok.span.start, kw_tok.span.end),
                        "func",
                        "replace with `func`",
                    )),
                );
                // Recovery: parse the rest as if `func` was written, so the
                // body and closing `}` are consumed properly and we don't
                // emit cascading "unexpected `}`" errors on subsequent
                // lines. The type checker will then flag `pritn` as
                // undefined and suggest `print`/`println`.
                // Recovery: consume tokens through the matching `}` so we
                // don't emit cascading "unexpected `}`" errors on subsequent
                // lines. The body inside is skipped; the user still gets the
                // "use `func` instead of `def`" hint above.
                let mut depth = 0u32;
                loop {
                    match self.peek_kind() {
                        TokenKind::LBrace => {
                            depth += 1;
                            self.advance();
                        }
                        TokenKind::RBrace => {
                            if depth == 0 {
                                self.advance();
                                break;
                            }
                            depth -= 1;
                            self.advance();
                        }
                        TokenKind::Eof => break,
                        _ => {
                            self.advance();
                        }
                    }
                }
                // Return a placeholder so parse_stmt_list can continue
                // parsing whatever follows the `}` (e.g. `greet("Zaid")`).
                // We don't advance pos here; parse_stmt_list will advance
                // past one token on the next iteration if we made no
                // progress, avoiding an EOF error.
                Stmt::Return {
                    value: None,
                    span: self.peek().span,
                    node_id: self.node_id(),
                }
            }
            // `public` is not a ZZ keyword; use `pub`
            TokenKind::Ident if self.peek().text == "public" => {
                let pub_tok = self.advance();
                self.push_error(
                    error_at(
                        "unexpected `public` — ZZ does not use `public`",
                        pub_tok.span,
                    )
                    .with_note("write `pub` instead of `public`")
                    .with_fixit(FixIt::safe(
                        Span::new(pub_tok.span.start, pub_tok.span.end),
                        "pub",
                        "replace with `pub`",
                    )),
                );
                self.parse_stmt()
            }
            // `class` is not a ZZ keyword; use `struct` + `impl`
            TokenKind::Ident if self.peek().text == "class" => {
                let class_tok = self.advance();
                self.push_error(
                    error_at(
                        "unexpected `class` — ZZ does not have classes",
                        class_tok.span,
                    )
                    .with_note("write `struct Name { ... }` instead of `class Name { ... }`")
                    .with_fixit(FixIt::safe(
                        Span::new(class_tok.span.start, class_tok.span.end),
                        "struct",
                        "replace with `struct`",
                    )),
                );
                self.parse_stmt()
            }
            // `new` is not a ZZ keyword; use struct literal syntax
            TokenKind::Ident if self.peek().text == "new" => {
                let new_tok = self.advance();
                self.push_error(
                    error_at("unexpected `new` — ZZ does not use `new`", new_tok.span)
                        .with_note("write `TypeName { ... }` instead of `new TypeName(...)`")
                        .with_fixit(FixIt::safe(
                            Span::new(new_tok.span.start, new_tok.span.end),
                            "",
                            "remove `new`",
                        )),
                );
                self.parse_stmt()
            }
            // `switch` is not a ZZ keyword; use `match`
            TokenKind::Ident if self.peek().text == "switch" => {
                let switch_tok = self.advance();
                self.push_error(
                    error_at(
                        "unexpected `switch` — ZZ does not have `switch`",
                        switch_tok.span,
                    )
                    .with_note("write `match` instead of `switch`")
                    .with_fixit(FixIt::safe(
                        Span::new(switch_tok.span.start, switch_tok.span.end),
                        "match",
                        "replace with `match`",
                    )),
                );
                self.parse_stmt()
            }
            // `goto` is not a ZZ keyword
            TokenKind::Ident if self.peek().text == "goto" => {
                let goto_tok = self.advance();
                self.push_error(error_at(
                    "unexpected `goto` — ZZ does not have `goto`",
                    goto_tok.span,
                ));
                self.parse_stmt()
            }
            _ => {
                // Try `IDENT: TYPE = expr` (explicit declaration). Backtrack
                // on failure so ordinary expressions still parse.
                let save_pos = self.pos;
                let save_errs = self.errors.len();
                if let Some(decl) = self.try_parse_explicit_decl(false, false) {
                    return decl;
                }
                self.pos = save_pos;
                self.errors.truncate(save_errs);

                // Recovery: `TYPE IDENT := expr` is the OLD syntax which is
                // no longer valid (now `IDENT: TYPE = expr`). Detect the
                // pattern and produce a usable Decl instead of degrading to
                // `Stmt::Expr(Ident("int"))` which the formatter would garble.
                if self.peek_kind_at(0) == TokenKind::Ident
                    && !matches!(&*self.peek().text, "true" | "false")
                    && self.peek_kind_at(1) == TokenKind::Ident
                    && self.peek_kind_at(2) == TokenKind::ColonEq
                {
                    let type_tok = self.peek().clone();
                    let type_name = type_tok.text.clone().into_owned();
                    let is_type_kw = matches!(
                        type_name.as_str(),
                        "int" | "float" | "bool" | "str" | "Option" | "Result"
                    );
                    if is_type_kw {
                        let ty = self.parse_type();
                        let name = self.advance(); // identifier
                        self.advance(); // `:=`
                        let value = self.parse_expr();
                        let span = ty.span.join(value.span());
                        self.push_error(error_at(
                            format!(
                                "invalid declaration: use `{}: {} = expr` (explicit type) or `{} := expr` (inferred type)",
                                name.text, type_name, name.text,
                            ),
                            span,
                        ));
                        return Stmt::Decl {
                            ty: Some(ty),
                            name: Ident {
                                name: name.text.into_owned(),
                                span: name.span,
                            },
                            value,
                            span,
                            node_id: self.node_id(),
                            pub_: false,
                            is_const: false,
                            is_state: false,
                        };
                    }
                }

                let expr = self.parse_expr();
                // `expr = expr` — assignment statement.
                if self.at(TokenKind::Assign) {
                    self.advance();
                    let value = self.parse_expr();
                    let span = expr.span().join(value.span());
                    return Stmt::Assign {
                        target: expr,
                        value,
                        span,
                        node_id: self.node_id(),
                    };
                }
                // `expr OP= value` — compound assignment (`x += 1`).
                // Same targets as `=` (validated by the checker); chaining
                // (`x += y += z`) is rejected with a hint.
                if let Some(op) = self.peek_compound_op() {
                    self.advance();
                    let value = self.parse_expr();
                    if self.peek_compound_op().is_some() {
                        self.error_here(
                            "cannot chain compound assignment\n\
                             hint: split into separate statements",
                        );
                    }
                    let span = expr.span().join(value.span());
                    return Stmt::CompoundAssign {
                        target: expr,
                        op,
                        value,
                        span,
                        node_id: self.node_id(),
                    };
                }
                Stmt::Expr(expr)
            }
        }
    }

    /// True when `atomic` at the current position is followed (skipping any
    /// statement-end tokens) by `{`. This allows `atomic\n{ ... }` to be
    /// parsed as an atomic block rather than as an identifier expression
    /// followed by a block statement.
    pub(crate) fn atomic_followed_by_block(&self) -> bool {
        let mut pos = self.pos + 1;
        while pos < self.toks.len() && self.toks[pos].kind == TokenKind::StmtEnd {
            pos += 1;
        }
        pos < self.toks.len() && self.toks[pos].kind == TokenKind::LBrace
    }

    /// Recover the verbatim source text of the statement just parsed after a
    /// rejected keyword (e.g. `let`/`var`), so the hint can mirror the user's
    /// real code instead of a static placeholder.
    ///
    /// `keyword_start` is the byte offset of the rejected keyword itself, so
    /// the "instead of" part covers the whole original construct (including
    /// any whitespace between the keyword and the rest of the statement).
    /// `pos_before` is the cursor right after the keyword was consumed.
    /// `parse_stmt` must already have run (consuming the rest of the
    /// statement). Returns `None` when nothing was consumed after the keyword
    /// (keyword at EOF or followed only by a terminator), in which case a
    /// static hint is used.
    ///
    /// Returns `(full, after)` where `full` spans from the keyword to the end
    /// of the consumed statement and `after` spans from right after the
    /// keyword to the end of the consumed statement.
    fn consumed_body_since(
        &mut self,
        keyword_start: u32,
        pos_before: usize,
    ) -> Option<(String, String)> {
        if self.pos <= pos_before {
            return None;
        }
        let full_start = keyword_start as usize;
        let after_start = self.toks[pos_before].span.start as usize;
        // `self.pos` sits on the terminator after the consumed statement, so
        // the last consumed token is at `self.pos - 1`.
        let end = self.toks[self.pos - 1].span.end as usize;
        Some((
            self.source[full_start..end].to_string(),
            self.source[after_start..end].to_string(),
        ))
    }

    /// True when the upcoming tokens form a `@link` directive rather than a
    /// function decorator: `@` `link` followed by `(` or a string literal.
    /// A bare `@link` followed by `func` is a decorator named `link`.
    pub(crate) fn is_link_directive(&self) -> bool {
        if self.peek_kind() != TokenKind::At {
            return false;
        }
        let next = self.toks.get(self.pos + 1);
        let after = self.toks.get(self.pos + 2);
        matches!((next, after), (Some(n), Some(a)) if n.kind == TokenKind::Ident
            && n.text == "link"
            && (a.kind == TokenKind::LParen || a.kind == TokenKind::Str))
    }

    pub(crate) fn parse_link(&mut self) -> Stmt {
        let at_tok = self.advance(); // `@`
        if self.at(TokenKind::Ident) && self.peek().text == "link" {
            self.advance();
        } else {
            self.error_here("expected `link` after `@` (e.g. `@link(\"sqlite3\")`)");
        }
        let lib = if self.eat(TokenKind::LParen) {
            let lib_tok = self.peek().clone();
            let lib = if self.at(TokenKind::Str) {
                self.advance().text.into_owned()
            } else {
                self.error_here("expected string literal in `@link(\"lib\")`");
                String::new()
            };
            if !self.eat(TokenKind::RParen) {
                self.error_missing_close(")", "expected `)` to close `@link(...)`", None);
            }
            let _ = lib_tok;
            lib
        } else if self.at(TokenKind::Str) {
            self.advance().text.into_owned()
        } else {
            self.error_here("expected `(\"lib\")` after `@link`");
            String::new()
        };
        if lib.is_empty() {
            self.error_here("`@link` requires a non-empty library name");
        }
        let span = at_tok.span.join(self.previous().span);
        Stmt::Link {
            lib,
            span,
            node_id: self.node_id(),
        }
    }

    pub(crate) fn parse_extern_block(&mut self) -> Stmt {
        let extern_tok = self.advance(); // `extern`
        let abi_tok = self.peek().clone();
        let abi = if self.at(TokenKind::Str) {
            self.advance().text.into_owned()
        } else {
            self.error_here("expected ABI string after `extern` (e.g. `extern \"C\"`)");
            String::new()
        };
        if abi != "C" {
            self.push_error(error_at(
                format!("unsupported extern ABI `{abi}` (expected `\"C\"`)"),
                abi_tok.span,
            ));
        }
        if !self.eat(TokenKind::LBrace) {
            self.error_here("expected `{` to start extern block");
            self.skip_to_rbrace();
        }
        let mut items = Vec::new();
        loop {
            self.skip_stmt_ends();
            if self.at(TokenKind::RBrace) || self.at(TokenKind::Eof) {
                break;
            }
            // A stray closer is not a sync point: `skip_to_stmt_end` stops
            // on any closing bracket, so the `func` fallback below would
            // re-report the same `)`/`]` forever. Consume it explicitly.
            if self.at_close() {
                self.error_stray_close(self.peek_kind());
                continue;
            }
            if !self.at(TokenKind::Func) {
                let before = self.pos;
                if self.at_ident("fn") {
                    self.error_here(
                        "extern functions are declared with `func`, not `fn`\n\
                         hint: write `func ping() -> int`",
                    );
                    // Rust spelling: swallow the whole signature. Stopping
                    // at the `)` inside `fn ping()` would turn one mistake
                    // into a stray-closer cascade.
                    while !self.at(TokenKind::StmtEnd)
                        && !self.at(TokenKind::RBrace)
                        && !self.at(TokenKind::Eof)
                    {
                        self.advance();
                    }
                } else {
                    self.error_here("expected `func` signature in extern block");
                    self.skip_to_stmt_end();
                }
                self.ensure_progress(before);
                continue;
            }
            let func_tok = self.advance(); // `func`
            let mut name = self
                .expect_ident()
                .unwrap_or_else(|| dummy_ident(self.peek().span));
            // Dotted ZZ-visible names for namespaced plugins
            // (`func zimg.resize(...)`).
            while self.eat(TokenKind::Dot) {
                let part = self
                    .expect_ident()
                    .unwrap_or_else(|| dummy_ident(self.peek().span));
                name.name.push('.');
                name.name.push_str(&part.name);
                name.span = name.span.join(part.span);
            }
            if self.at(TokenKind::Lt) {
                self.error_here("extern functions cannot have generic parameters");
            }
            if !self.eat(TokenKind::LParen) {
                self.error_here("expected `(` after extern function name");
            } else {
                self.push_delim(TokenKind::LParen, self.previous().span);
            }
            let params = self.parse_param_list();
            if !self.eat(TokenKind::RParen) {
                self.error_missing_close(")", "expected `)` after extern parameters", None);
            } else {
                self.pop_delim(TokenKind::RParen, self.previous().span);
            }
            let ret = if self.eat(TokenKind::Arrow) {
                Some(self.parse_type())
            } else {
                None
            };
            // Optional explicit C symbol override:
            // `func zimg.resize(...) -> int = "zimg_resize_impl";`
            // Absent = derive from the ZZ name (`.` → `_`).
            // Note: `=` lexes as Assign (Eq is `==`).
            let c_symbol = if self.eat(TokenKind::Assign) {
                if self.at(TokenKind::Str) {
                    Some(self.advance().text.into_owned())
                } else {
                    self.error_here("expected string literal for C symbol name");
                    None
                }
            } else {
                None
            };
            // Extern signatures have no body — must end the statement here.
            let span = func_tok.span.join(
                ret.as_ref()
                    .map(|t| t.span)
                    .unwrap_or_else(|| params.last().map(|p| p.span).unwrap_or(name.span)),
            );
            items.push(ExternFunc {
                name,
                params,
                ret,
                c_symbol,
                span,
            });
            // A trailing `{` means the user wrote a body — reject it.
            if self.at(TokenKind::LBrace) {
                self.error_here("extern function signatures must not have a body");
                // Skip the block to recover.
                self.advance();
                self.skip_to_rbrace();
                self.eat(TokenKind::RBrace);
            }
        }
        let end = if self.eat(TokenKind::RBrace) {
            self.previous().span
        } else {
            self.error_missing_close("}", "expected `}` to close extern block", None);
            self.peek().span
        };
        let span = extern_tok.span.join(end);
        Stmt::ExternBlock {
            abi: if abi.is_empty() { "C".to_string() } else { abi },
            items,
            span,
            node_id: self.node_id(),
        }
    }

    pub(crate) fn parse_struct(&mut self, pub_: bool) -> Stmt {
        let struct_tok = self.advance();
        let name = self.parse_dotted_ident();
        let generics = self.parse_struct_generics();
        if !self.eat(TokenKind::LBrace) {
            self.error_here("expected `{` to start struct body");
            // Recovery: skip to the closing brace so the field loop below
            // terminates instead of spinning on an unconsumable token.
            self.skip_to_rbrace();
        }
        let mut fields = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let start_pos = self.pos;
            self.skip_stmt_ends();
            if self.at(TokenKind::RBrace) {
                break;
            }
            // Embedded (anonymous) field: a bare type name with no `:`,
            // e.g. `Base,` in `struct User { Base, age: int }`. The field
            // name defaults to the type's last segment (`pkg.Base` → `Base`).
            if self.at(TokenKind::Ident) && self.is_embedded_field_start() {
                let fty = self.parse_type_base();
                match &fty.kind {
                    zz_span_ast::ast::TyKind::Named(full, _) => {
                        let base = full.rsplit('.').next().unwrap_or(full).to_string();
                        let fname = zz_span_ast::ast::Ident {
                            name: base,
                            span: fty.span,
                        };
                        fields.push((fname, fty));
                    }
                    _ => {
                        self.push_error(error_at(
                            "embedded struct field must be a struct type",
                            fty.span,
                        ));
                    }
                }
                if self.eat(TokenKind::Comma) {
                    continue;
                }
                self.skip_stmt_ends();
                if !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
                    self.error_here("expected `,` or `}` after field");
                }
                if self.pos == start_pos {
                    self.advance();
                }
                continue;
            }
            let fname = self
                .expect_ident()
                .unwrap_or_else(|| dummy_ident(self.peek().span));
            if !self.eat(TokenKind::Colon) {
                self.error_here("expected `:` after field name");
            }
            let fty = self.parse_type();
            fields.push((fname, fty));
            if self.eat(TokenKind::Comma) {
                continue;
            }
            self.skip_stmt_ends();
            if !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
                self.error_here("expected `,` or `}` after field");
            }
            // Progress guard: if an error path failed to consume anything,
            // force-advance so recovery always terminates.
            if self.pos == start_pos {
                self.advance();
            }
        }
        let end = if self.eat(TokenKind::RBrace) {
            self.previous().span
        } else {
            self.error_missing_close("}", "expected `}` to close struct body", None);
            self.peek().span
        };
        let span = struct_tok.span.join(end);
        Stmt::Struct {
            name,
            generics,
            fields,
            span,
            node_id: self.node_id(),
            pub_,
            decorators: Vec::new(),
        }
    }

    /// Parse `<T, U>` after a struct/impl name. Plain identifiers only:
    /// storage and receivers need no trait bounds (`<T: Num>` is rejected
    /// with a hint to bound at the function instead).
    pub(crate) fn parse_struct_generics(&mut self) -> Vec<zz_span_ast::ast::Ident> {
        if !self.eat(TokenKind::Lt) {
            // Rust-style `struct Box[T]`: ZZ declares type parameters with
            // `<T>` (`[T]` makes an array type).
            if self.at(TokenKind::LBracket) {
                return self.parse_misplaced_bracket_struct_generics();
            }
            return Vec::new();
        }
        let mut gs = Vec::new();
        loop {
            let name = self
                .expect_ident()
                .unwrap_or_else(|| dummy_ident(self.peek().span));
            if self.eat(TokenKind::Colon) {
                self.error_here(
                    "struct type parameters do not take bounds\n\
                     hint: bound the generic function instead (e.g. `func get<T: Num>(b: Box<T>)`)",
                );
                // Skip the bound list so recovery lands on `,`/`>`.
                while !self.at(TokenKind::Comma)
                    && !self.at(TokenKind::Gt)
                    && !self.at(TokenKind::Eof)
                {
                    self.advance();
                }
            }
            gs.push(name);
            if self.eat(TokenKind::Comma) {
                continue;
            }
            break;
        }
        if !self.eat_gt_close() {
            self.error_here("expected `>` to close generic parameters");
        }
        gs
    }

    pub(crate) fn parse_impl(&mut self, pub_: bool) -> Stmt {
        let impl_tok = self.advance();
        let first = self.parse_dotted_ident();
        let generics = self.parse_struct_generics();
        // `impl Trait for Type { ... }` — the first name is the trait and the
        // second the implementing type. Methods register under the *type*
        // (so `value.method()` resolves unchanged) and the pair is recorded
        // for bound checking.
        let (trait_name, name) = if self.eat(TokenKind::For) {
            let target = self.parse_dotted_ident();
            if self.at(TokenKind::Lt) {
                self.error_here(
                    "`impl Trait for Type<...>` is not supported yet\n\
                     hint: implement the trait on the unparameterized type and use a generic function bound instead",
                );
                // Consume the arguments so the body still parses.
                let _ = self.parse_struct_generics();
            }
            (Some(first), target)
        } else {
            (None, first)
        };
        if !self.eat(TokenKind::LBrace) {
            self.error_here("expected `{` to start impl body");
            self.skip_to_rbrace();
        }
        let mut methods = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            self.skip_stmt_ends();
            if self.at(TokenKind::RBrace) {
                break;
            }
            match self.peek_kind() {
                TokenKind::Func => {
                    methods.push(self.parse_func(false));
                }
                TokenKind::Pub => {
                    let _pub_tok = self.advance();
                    if self.peek_kind() == TokenKind::Func {
                        methods.push(self.parse_func(true));
                    } else if self.peek_kind() == TokenKind::At && !self.is_link_directive() {
                        methods.push(self.parse_decorated_func(true));
                    } else {
                        self.error_here("expected `func` after `pub` in impl block");
                    }
                }
                TokenKind::At => {
                    if self.is_link_directive() {
                        self.error_here("`@link` is not allowed inside `impl` blocks");
                        self.parse_link();
                    } else {
                        methods.push(self.parse_decorated_func(false));
                    }
                }
                _ => {
                    self.error_here("expected `func` in impl block");
                    // Skip to next statement or end of block
                    if self.pos < self.toks.len() {
                        self.advance();
                    }
                }
            }
        }
        let end = if self.eat(TokenKind::RBrace) {
            self.previous().span
        } else {
            self.error_missing_close("}", "expected `}` to close impl body", None);
            self.peek().span
        };
        let span = impl_tok.span.join(end);
        Stmt::Impl {
            name,
            generics,
            methods,
            span,
            node_id: self.node_id(),
            pub_,
            trait_name,
        }
    }

    /// Parse `trait Name { func m(self) ... }` — signatures only.
    pub(crate) fn parse_trait(&mut self, pub_: bool) -> Stmt {
        let trait_tok = self.advance();
        let name = self.parse_dotted_ident();
        if self.at(TokenKind::Lt) {
            self.error_here(
                "traits cannot take type parameters yet\n\
                 hint: make the *use site* generic (`func f<T: Draw>(x: T)`) and implement the trait on a concrete type",
            );
            // Consume the parameter list so the body still parses.
            let _ = self.parse_struct_generics();
        }
        if !self.eat(TokenKind::LBrace) {
            self.error_here("expected `{` to start trait body");
            self.skip_to_rbrace();
        }
        let mut methods = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            self.skip_stmt_ends();
            if self.at(TokenKind::RBrace) {
                break;
            }
            if self.at(TokenKind::Pub) {
                // Methods in a trait are always public; accept and drop `pub`
                // so a copy-pasted impl signature still parses.
                let pub_tok = self.advance();
                if !self.at(TokenKind::Func) {
                    self.error_here("expected `func` after `pub` in trait body");
                    let _ = pub_tok;
                    continue;
                }
            }
            if self.at(TokenKind::Func) {
                methods.push(self.parse_trait_method());
            } else {
                self.error_here(
                    "expected a method signature (`func name(self, ...)`) in trait body",
                );
                if self.pos < self.toks.len() {
                    self.advance();
                }
            }
        }
        let end = if self.eat(TokenKind::RBrace) {
            self.previous().span
        } else {
            self.error_missing_close("}", "expected `}` to close trait body", None);
            self.peek().span
        };
        let span = trait_tok.span.join(end);
        Stmt::Trait {
            name,
            methods,
            span,
            node_id: self.node_id(),
            pub_,
            deprecated: None,
            decorators: Vec::new(),
        }
    }

    /// One `func name(self, ...) -> Ty` signature inside a `trait` body.
    /// No body, no generics: the parser reports a `{` block with a hint.
    pub(crate) fn parse_trait_method(&mut self) -> zz_span_ast::ast::TraitMethod {
        let func_tok = self.advance();
        let name = self
            .expect_ident()
            .map(|i| i.name)
            .unwrap_or_else(|| "?".to_string());
        if !self.eat(TokenKind::LParen) {
            self.error_here("expected `(` after method name");
        } else {
            self.push_delim(TokenKind::LParen, self.previous().span);
        }
        let params = self.parse_param_list();
        if !self.eat(TokenKind::RParen) {
            self.error_missing_close(")", "expected `)` after parameters", None);
        } else {
            self.pop_delim(TokenKind::RParen, self.previous().span);
        }
        let ret = if self.eat(TokenKind::Arrow) {
            Some(self.parse_type())
        } else {
            None
        };
        let end = ret.as_ref().map(|t| t.span).unwrap_or(self.previous().span);
        let span = func_tok.span.join(end);
        // Trait methods are declarations: a body belongs in the impl block.
        if self.at(TokenKind::LBrace) {
            self.error_here(
                "trait methods declare a signature only\n\
                 hint: write the body in `impl Trait for Type { ... }`",
            );
            let _ = self.parse_block();
        }
        zz_span_ast::ast::TraitMethod {
            name,
            params,
            ret,
            span,
        }
    }

    pub(crate) fn parse_for(&mut self) -> Stmt {
        let for_tok = self.advance();
        let first = self
            .expect_ident()
            .unwrap_or_else(|| dummy_ident(for_tok.span));
        let mut vars = vec![first];
        // for k, v in dict
        while self.eat(TokenKind::Comma) {
            let v = self
                .expect_ident()
                .unwrap_or_else(|| dummy_ident(for_tok.span));
            vars.push(v);
        }
        if !self.eat(TokenKind::In) {
            self.error_here("expected `in` after loop variable");
        }
        let iter = self.parse_expr();
        let body = self.parse_block();
        let span = for_tok.span.join(body.span);
        Stmt::For {
            vars,
            iter: Box::new(iter),
            body,
            span,
            node_id: self.node_id(),
        }
    }

    /// One dotted import path segment, allowing `-` joins (`my-app`).
    /// Hyphens are only special here: everywhere else `-` stays Minus
    /// and idents stay bare, so `a - b` in expression position still
    /// parses as subtraction. Aliases and bindings never take hyphens.
    pub(crate) fn parse_import_segment(&mut self) -> Option<(String, Span)> {
        let first = self.expect_ident()?;
        let mut name = first.name;
        let mut span = first.span;
        while self.eat(TokenKind::Minus) {
            let Some(cont) = self.expect_ident() else {
                break;
            };
            name.push('-');
            name.push_str(&cont.name);
            span = span.join(cont.span);
        }
        Some((name, span))
    }

    pub(crate) fn parse_import(&mut self, pub_: bool) -> Stmt {
        let import_tok = self.advance();
        // `import "std.str"` — quotes are not used on import paths in ZZ.
        if self.at(TokenKind::Str) {
            let str_tok = self.advance();
            self.push_error(
                error_at("unexpected string literal after `import`", str_tok.span)
                    .with_note("write `import std.str` instead of `import \"std.str\"`")
                    .with_fixit(FixIt::safe(
                        Span::new(str_tok.span.start, str_tok.span.end),
                        "",
                        "remove quotes",
                    )),
            );
            return Stmt::Import {
                path: vec!["".to_string()],
                alias: None,
                items: Vec::new(),
                span: import_tok.span.join(str_tok.span),
                pub_,
                node_id: self.node_id(),
            };
        }
        let mut path = Vec::new();
        if let Some((seg, _)) = self.parse_import_segment() {
            path.push(seg);
        }
        while self.eat(TokenKind::Dot) {
            if let Some((seg, _)) = self.parse_import_segment() {
                path.push(seg);
            }
        }
        let alias = if self.eat(TokenKind::As) {
            self.expect_ident().map(|id| id.name)
        } else {
            None
        };
        // Parse optional selective import list: `import module(A, B, *)`
        let items = if self.eat(TokenKind::LParen) {
            let mut items = Vec::new();
            while self.peek_kind() != TokenKind::RParen {
                if self.peek_kind() == TokenKind::Star {
                    let tok = self.advance();
                    items.push(ImportItem::Wildcard { span: tok.span });
                } else if let Some((name, seg_span)) = self.parse_import_segment() {
                    let item_alias = if self.eat(TokenKind::As) {
                        self.expect_ident().map(|id| id.name)
                    } else {
                        None
                    };
                    items.push(ImportItem::Named {
                        name,
                        alias: item_alias,
                        span: seg_span,
                    });
                }
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.eat(TokenKind::RParen);
            items
        } else {
            Vec::new()
        };
        let span = import_tok.span.join(self.previous().span);
        Stmt::Import {
            path,
            alias,
            items,
            span,
            node_id: self.node_id(),
            pub_,
        }
    }

    pub(crate) fn parse_short_decl(&mut self, pub_: bool, is_const: bool) -> Stmt {
        let name = self.advance(); // identifier
        self.advance(); // `:=`
        let value = self.parse_expr();
        let span = name.span.join(value.span());
        Stmt::Decl {
            ty: None,
            name: Ident {
                name: name.text.into_owned(),
                span: name.span,
            },
            value,
            span,
            node_id: self.node_id(),
            pub_,
            is_const,
            is_state: false,
        }
    }

    /// Parse `const x = expr` or `const x: Type = expr` — an immutable
    /// binding. Unlike plain declarations, `const` uses `=` for both the
    /// inferred and the annotated form.
    pub(crate) fn parse_const_decl(&mut self, pub_: bool) -> Stmt {
        let const_tok = self.advance(); // `const`
        let name = self.advance(); // identifier
        let ty = if self.eat(TokenKind::Colon) {
            Some(self.parse_type())
        } else {
            None
        };
        if !self.eat(TokenKind::Assign) {
            let span = self.peek().span;
            if self.at(TokenKind::ColonEq) {
                // `const x := 4` — const takes `=`, not `:=`. Report a
                // targeted message naming the supported form and offer a
                // one-token replacement, then consume `:=` so the value
                // still parses instead of cascading.
                self.push_error(
                    error_at(
                        "expected `=` after `const` name — `const` uses `=`, not `:=`",
                        span,
                    )
                    .with_fixit(FixIt::safe(
                        span,
                        "=",
                        "replace `:=` with `=`",
                    )),
                );
                self.advance(); // consume `:=`
            } else {
                self.error_here("expected `=` after const declaration");
            }
        }
        let value = self.parse_expr();
        let span = const_tok.span.join(value.span());
        Stmt::Decl {
            ty,
            name: Ident {
                name: name.text.into_owned(),
                span: name.span,
            },
            value,
            span,
            node_id: self.node_id(),
            pub_,
            is_const: true,
            is_state: false,
        }
    }

    /// Parse `state NAME := expr` or `state NAME: T = expr` (and the `pub`
    /// variant). `state` is a contextual keyword: it is only a declaration
    /// introducer when immediately followed by an identifier.
    pub(crate) fn parse_state_decl(&mut self, pub_: bool) -> Stmt {
        let state_tok = self.advance(); // `state`
        let name = self
            .expect_ident()
            .unwrap_or_else(|| dummy_ident(state_tok.span));
        let (ty, value) = if self.eat(TokenKind::Colon) {
            // `state NAME: T = expr`
            let ty = self.parse_type();
            if !self.eat(TokenKind::Assign) {
                self.error_here("expected `=` after `state` type annotation");
            }
            let value = self.parse_expr();
            (Some(ty), value)
        } else if self.eat(TokenKind::ColonEq) {
            // `state NAME := expr`
            let value = self.parse_expr();
            (None, value)
        } else {
            self.error_here(
                "expected `:=` or `: type =` after `state` name\n\
                 hint: write `state name := expr` or `state name: T = expr`",
            );
            let value = self.parse_expr();
            (None, value)
        };
        let span = state_tok.span.join(value.span());
        Stmt::Decl {
            ty,
            name: Ident {
                name: name.name.clone(),
                span: name.span,
            },
            value,
            span,
            node_id: self.node_id(),
            pub_,
            is_const: false,
            is_state: true,
        }
    }

    /// Parse `atomic { ... }` — execute the body while holding the shared
    /// state lock. `atomic` is a contextual keyword at statement start.
    pub(crate) fn parse_atomic(&mut self) -> Stmt {
        let atomic_tok = self.advance(); // `atomic`
                                         // `parse_block` eats the opening `{`; we only consume `atomic` here.
        let body = self.parse_block();
        let span = atomic_tok.span.join(body.span);
        Stmt::Atomic {
            body,
            span,
            node_id: self.node_id(),
        }
    }

    /// Parse `(a, b) := expr` — tuple destructuring declaration.
    pub(crate) fn parse_destructure_decl(&mut self, _pub_: bool) -> Stmt {
        let lparen = self.advance(); // `(`
        let mut pats = Vec::new();
        // Parse first pattern
        pats.push(self.parse_pattern());
        // Parse remaining patterns
        while self.eat(TokenKind::Comma) {
            if self.at(TokenKind::RParen) {
                break;
            }
            pats.push(self.parse_pattern());
        }
        let rparen = if self.eat(TokenKind::RParen) {
            self.previous().span
        } else {
            self.error_missing_close(")", "expected `)` to close destructuring pattern", None);
            self.peek().span
        };
        // Parse `:=`
        if !self.eat(TokenKind::ColonEq) {
            self.error_here("expected `:=` after destructuring pattern");
        }
        let value = self.parse_expr();
        let span = lparen.span.join(value.span());
        Stmt::Destructure {
            pat: Pattern::Tuple {
                pats,
                span: lparen.span.join(rparen),
                node_id: self.node_id(),
            },
            value,
            span,
            node_id: self.node_id(),
        }
    }

    /// Map a compound-assignment token (`+=`, `<<=`, …) to its binary
    /// operator, or `None` when the next token isn't one.
    pub(crate) fn peek_compound_op(&self) -> Option<BinOp> {
        match self.peek_kind() {
            TokenKind::PlusEq => Some(BinOp::Add),
            TokenKind::MinusEq => Some(BinOp::Sub),
            TokenKind::StarEq => Some(BinOp::Mul),
            TokenKind::SlashEq => Some(BinOp::Div),
            TokenKind::PercentEq => Some(BinOp::Rem),
            TokenKind::StarStarEq => Some(BinOp::Pow),
            TokenKind::AmpEq => Some(BinOp::BitAnd),
            TokenKind::PipeEq => Some(BinOp::BitOr),
            TokenKind::CaretEq => Some(BinOp::BitXor),
            TokenKind::ShlEq => Some(BinOp::Shl),
            TokenKind::ShrEq => Some(BinOp::Shr),
            _ => None,
        }
    }

    /// True when the upcoming tokens form a bare destructuring head:
    /// `Ident (, Ident)+ :=`. (`_` lexes as `Ident`, so wildcards are
    /// included.) Anything else starting with `Ident` is a short decl,
    /// call, or expression — never a bare destructure.
    pub(crate) fn at_bare_destructure(&self) -> bool {
        if self.peek_kind_at(0) != TokenKind::Ident {
            return false;
        }
        let mut i = 1usize;
        // Require at least one `, Ident` pair (a lone `x := ...` is a
        // short declaration, handled elsewhere).
        let mut pairs = 0u32;
        while self.peek_kind_at(i) == TokenKind::Comma
            && self.peek_kind_at(i + 1) == TokenKind::Ident
        {
            pairs += 1;
            i += 2;
        }
        pairs > 0 && self.peek_kind_at(i) == TokenKind::ColonEq
    }

    /// True when the upcoming `(...)` is a destructuring declaration head:
    /// the matching `)` is followed by `:=`. Disambiguates tuple-expression
    /// tails like `(a, a + 1)` (no `:=`, parses as `Stmt::Expr`) from real
    /// destructures like `(a, b) := expr` (#367). Nested parens balance;
    /// any terminator before the close means "not a destructure".
    pub(crate) fn at_paren_destructure(&self) -> bool {
        if self.peek_kind_at(0) != TokenKind::LParen {
            return false;
        }
        let mut depth = 0u32;
        let mut i = 0usize;
        loop {
            match self.peek_kind_at(i) {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                    if depth == 0 {
                        return self.peek_kind_at(i + 1) == TokenKind::ColonEq;
                    }
                }
                TokenKind::Eof | TokenKind::StmtEnd | TokenKind::RBrace | TokenKind::RBracket => {
                    return false
                }
                _ => {}
            }
            i += 1;
            if i > 512 {
                return false;
            }
        }
    }

    /// True when the upcoming tokens declare a type alias: `type` +
    /// name. `type` is contextual — anywhere else it lexes and parses
    /// as a plain identifier (`json.type(x)`, `type := 1`, struct
    /// fields named `type` all keep working). Two adjacent identifiers
    /// never form a valid statement, so every `type Name` parses as an
    /// alias; a missing `=` reports from `parse_type_alias` instead of
    /// a bare "expected end of statement".
    pub(crate) fn at_type_alias_start(&self) -> bool {
        if self.peek_kind_at(0) != TokenKind::Ident {
            return false;
        }
        let is_type = self
            .toks
            .get(self.pos)
            .map(|t| &*t.text == "type")
            .unwrap_or(false);
        if !is_type {
            return false;
        }
        self.peek_kind_at(1) == TokenKind::Ident
    }

    /// Parse `type Name = Type` / `type Name<T> = Type` (dotted names
    /// allowed, mirroring `struct shapes.Point`). Generics are plain
    /// identifiers, same rule as structs.
    pub(crate) fn parse_type_alias(&mut self, pub_: bool) -> Stmt {
        let type_tok = self.advance(); // `type`
        let name = self.parse_dotted_ident();
        let generics = self.parse_struct_generics();
        if !self.eat(TokenKind::Assign) {
            self.error_here("expected `=` after type alias name (e.g. `type Tokens = [Token]`)");
        }
        let target = self.parse_type();
        let span = type_tok.span.join(target.span);
        Stmt::TypeAlias {
            name,
            generics,
            target,
            span,
            node_id: self.node_id(),
            pub_,
            decorators: Vec::new(),
        }
    }

    /// True when the upcoming tokens declare a user enum: `enum` + name.
    /// Same contextual rule as type aliases — anywhere else `enum`
    /// lexes and parses as a plain identifier.
    pub(crate) fn at_enum_start(&self) -> bool {
        if self.peek_kind_at(0) != TokenKind::Ident {
            return false;
        }
        let is_enum = self
            .toks
            .get(self.pos)
            .map(|t| &*t.text == "enum")
            .unwrap_or(false);
        if !is_enum {
            return false;
        }
        self.peek_kind_at(1) == TokenKind::Ident
    }

    /// Parse `enum Name { Variant, Other(Payload) }` /
    /// `enum Name[T] { ... }` (dotted names allowed, mirroring structs).
    /// Variants are comma- or newline-separated; each takes an optional
    /// single parenthesized payload type. Generic parameters are plain
    /// identifiers, same rule as structs.
    pub(crate) fn parse_enum(&mut self, pub_: bool) -> Stmt {
        let enum_tok = self.advance(); // `enum`
        let name = self.parse_dotted_ident();
        let generics = self.parse_struct_generics();
        // Opt-in variable mode: `enum Name.. { ... }` lays values out as
        // tag + the active variant's payload only (no heap object, no
        // padding to the largest variant). Fixed mode is the default.
        let variable = self.eat(TokenKind::DotDot);
        if !self.eat(TokenKind::LBrace) {
            self.error_here(
                "expected `{` to start enum body (e.g. `enum Token { Eof, IntLit(int) }`)",
            );
            self.skip_to_rbrace();
        }
        let mut variants = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let start_pos = self.pos;
            self.skip_stmt_ends();
            if self.at(TokenKind::RBrace) || self.at(TokenKind::Eof) {
                break;
            }
            let Some(vname) = self.expect_ident() else {
                let before = self.pos;
                self.skip_to_stmt_end();
                self.ensure_progress(before);
                continue;
            };
            // Duplicate variant names report here (clearer than a
            // checker "already defined" — the enum is the context).
            // Compare names only: `Ident` equality includes spans.
            if variants
                .iter()
                .any(|(v, _): &(Ident, _)| v.name == vname.name)
            {
                self.push_error(error_at(
                    format!(
                        "duplicate variant `{}` in enum `{}`",
                        vname.name,
                        name.join(".")
                    ),
                    vname.span,
                ));
            }
            // Payload type may be a single type `IntLit(int)` or a tuple
            // `(str, int)` for multi-field variants. `parse_type` consumes
            // the surrounding parens for both `(T)` and `(T1, T2, ...)`.
            let payload = if self.at(TokenKind::LParen) {
                Some(self.parse_type())
            } else {
                None
            };
            variants.push((vname, payload));
            if self.eat(TokenKind::Comma) {
                continue;
            }
            self.skip_stmt_ends();
            if !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
                self.error_here("expected `,` or `}` after variant");
            }
            if self.pos == start_pos {
                self.advance();
            }
        }
        if variants.is_empty() {
            self.push_error(error_at(
                "enum must declare at least one variant (e.g. `enum Token { Eof }`)",
                enum_tok.span,
            ));
        }
        let end = if self.eat(TokenKind::RBrace) {
            self.previous().span
        } else {
            self.error_missing_close("}", "expected `}` to close enum body", None);
            self.peek().span
        };
        let span = enum_tok.span.join(end);
        Stmt::Enum {
            name,
            generics,
            variants,
            span,
            node_id: self.node_id(),
            pub_,
            variable,
            decorators: Vec::new(),
        }
    }

    /// Parse `a, b := expr` — bare tuple destructuring declaration.
    /// Same AST as `(a, b) := expr`: elements parse as full patterns
    /// (bindings and `_` wildcards), checked and evaluated by the
    /// shared `Stmt::Destructure` paths on all engines.
    pub(crate) fn parse_bare_destructure_decl(&mut self) -> Stmt {
        let start = self.peek().span;
        let mut pats = Vec::new();
        loop {
            pats.push(self.parse_pattern());
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let pat_end = self.previous().span;
        if !self.eat(TokenKind::ColonEq) {
            self.error_here("expected `:=` after destructuring pattern");
        }
        let value = self.parse_expr();
        let span = start.join(value.span());
        Stmt::Destructure {
            pat: Pattern::Tuple {
                pats,
                span: start.join(pat_end),
                node_id: self.node_id(),
            },
            value,
            span,
            node_id: self.node_id(),
        }
    }

    /// Parse `IDENT: TYPE = expr`; returns `None` (with position restored by
    /// the caller) when the statement is not an explicit declaration.
    pub(crate) fn try_parse_explicit_decl(&mut self, pub_: bool, is_const: bool) -> Option<Stmt> {
        // Must start with an identifier.
        if !self.at(TokenKind::Ident) {
            return None;
        }
        let name = self.advance();
        // Then a colon.
        if !self.eat(TokenKind::Colon) {
            return None;
        }
        // Then a type.
        let ty = self.parse_type();
        // Then `=`. But `:=` here is a common mistake from other languages.
        if self.at(TokenKind::ColonEq) {
            let colon_eq_tok = self.advance(); // `:=`
            let value = self.parse_expr();
            let span = name.span.join(value.span());
            let type_name = match &ty.kind {
                TyKind::Int => "int",
                TyKind::Float => "float",
                TyKind::Bool => "bool",
                TyKind::Str => "str",
                TyKind::Unit => "unit",
                TyKind::Named(n, _) => n.as_str(),
                _ => "type",
            };
            let decl = format!("{}: {}", name.text, type_name);
            self.push_error(
                error_at(
                    format!(
                        "invalid declaration: use `{decl} = expr` or `{name} := expr`",
                        name = name.text,
                    ),
                    colon_eq_tok.span,
                )
                .with_fixit(FixIt::safe(
                    Span::new(colon_eq_tok.span.start, colon_eq_tok.span.end),
                    "=",
                    "replace `:=` with `=`",
                )),
            );
            return Some(Stmt::Decl {
                ty: Some(ty),
                name: Ident {
                    name: name.text.into_owned(),
                    span: name.span,
                },
                value,
                span,
                node_id: self.node_id(),
                pub_,
                is_const,
                is_state: false,
            });
        }
        if !self.eat(TokenKind::Assign) {
            return None;
        }
        let value = self.parse_expr();
        let span = name.span.join(value.span());
        Some(Stmt::Decl {
            ty: Some(ty),
            name: Ident {
                name: name.text.into_owned(),
                span: name.span,
            },
            value,
            span,
            node_id: self.node_id(),
            pub_,
            is_const,
            is_state: false,
        })
    }

    pub(crate) fn parse_func(&mut self, pub_: bool) -> Stmt {
        let func_tok = self.advance();
        let name = self.parse_dotted_ident();
        let mut generics = if self.eat(TokenKind::Lt) {
            let mut gs = Vec::new();
            loop {
                let name = self
                    .expect_ident()
                    .unwrap_or_else(|| dummy_ident(self.peek().span));
                let start = name.span;
                let bounds = self.parse_trait_bounds();
                let end = self.previous().span;
                let span = start.join(end);
                gs.push(TypeParam { name, bounds, span });
                if self.eat(TokenKind::Comma) {
                    continue;
                }
                break;
            }
            if !self.eat(TokenKind::Gt) {
                self.error_here("expected `>` to close generic parameters");
            }
            gs
        } else {
            Vec::new()
        };
        // Rust-style `func first[T](...)`: ZZ declares generics with `<T>`
        // (`[T]` makes an array type). Parse the bracketed
        // list for recovery and show the right way with a fix.
        if generics.is_empty() && self.at(TokenKind::LBracket) {
            generics = self.parse_misplaced_bracket_generics();
        }
        if !self.eat(TokenKind::LParen) {
            self.error_here("expected `(` after function name");
        } else {
            self.push_delim(TokenKind::LParen, self.previous().span);
        }
        let params = self.parse_param_list();
        if !self.eat(TokenKind::RParen) {
            self.error_missing_close(")", "expected `)` after parameters", None);
        } else {
            self.pop_delim(TokenKind::RParen, self.previous().span);
        }
        let ret = if self.eat(TokenKind::Arrow) {
            Some(self.parse_type())
        } else {
            None
        };
        let body = self.parse_block();
        let span = func_tok.span.join(body.span);
        Stmt::Func {
            name,
            generics,
            params,
            ret,
            body,
            span,
            node_id: self.node_id(),
            pub_,
            decorators: Vec::new(),
        }
    }

    /// Parse `: Bound(+Bound)*` after a type parameter name. Shared by the
    /// `<T: Num>` path and the misplaced-`[T: Num]` recovery path.
    pub(crate) fn parse_trait_bounds(&mut self) -> Vec<TraitBound> {
        let mut bounds = Vec::new();
        if self.eat(TokenKind::Colon) {
            loop {
                if let Some(id) = self.expect_ident() {
                    match id.name.as_str() {
                        "Num" => bounds.push(TraitBound::Num),
                        "Ord" => bounds.push(TraitBound::Ord),
                        "Eq" => bounds.push(TraitBound::Eq),
                        "Display" => bounds.push(TraitBound::Display),
                        // Any other name is a user trait. Single-file parsing
                        // cannot see the trait table, but it can catch typos of
                        // the built-in bounds via prefix fallback (`Number` →
                        // `Num`) and suggest a fix right here.
                        other => {
                            let suggestion = BUILTIN_BOUNDS.iter().find(|b| other.starts_with(*b));
                            if let Some(sugg) = suggestion {
                                self.push_error(
                                    error_at(
                                        format!(
                                            "unknown trait bound `{other}` (expected `Num`, `Ord`, `Eq`, `Display`, or a declared trait)"
                                        ),
                                        id.span,
                                    )
                                    .with_fixit(FixIt::safe(
                                        id.span,
                                        sugg.to_string(),
                                        format!("replace `{other}` with `{sugg}`"),
                                    )),
                                );
                            }
                            bounds.push(TraitBound::User(other.to_string(), id.span));
                        }
                    }
                }
                if self.eat(TokenKind::Plus) {
                    continue;
                }
                break;
            }
        }
        bounds
    }

    /// Recover `func first[T](...)`: parse the bracketed names (with optional
    /// bounds) into real type parameters, then report the right syntax with
    /// an `<...>` fix. The body and call sites check normally afterwards,
    /// so one typo never cascades.
    pub(crate) fn parse_misplaced_bracket_generics(&mut self) -> Vec<TypeParam> {
        let open = self.advance(); // `[`
        let mut gs = Vec::new();
        loop {
            if self.at(TokenKind::RBracket) || self.at(TokenKind::Eof) {
                break;
            }
            // Bail out of garbage (e.g. `func f[0]`) without looping forever.
            if !matches!(self.peek_kind(), TokenKind::Ident) {
                self.error_here(format!(
                    "expected type parameter name, found {}",
                    self.peek_kind().describe()
                ));
                self.skip_to_stmt_end();
                break;
            }
            let name = self
                .expect_ident()
                .unwrap_or_else(|| dummy_ident(self.peek().span));
            let start = name.span;
            let bounds = self.parse_trait_bounds();
            let end = self.previous().span;
            let span = start.join(end);
            gs.push(TypeParam { name, bounds, span });
            if self.eat(TokenKind::Comma) {
                continue;
            }
            break;
        }
        let end = if self.eat(TokenKind::RBracket) {
            self.previous().span
        } else {
            self.error_missing_close("]", "expected `]` to close generic parameters", None);
            self.peek().span
        };
        let bracket_span = open.span.join(end);
        let fixed = format!(
            "<{}>",
            gs.iter()
                .map(|p| {
                    if p.bounds.is_empty() {
                        p.name.name.clone()
                    } else {
                        format!(
                            "{}: {}",
                            p.name.name,
                            p.bounds
                                .iter()
                                .map(|b| b.name())
                                .collect::<Vec<_>>()
                                .join(" + ")
                        )
                    }
                })
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.push_error(
            error_at(
                "generic parameters are declared with `<T>`, not `[T]`",
                bracket_span,
            )
            .with_note(format!(
                "write `{fixed}` instead (`[T]` makes an array type, e.g. `[int]`; apply a generic type with `<T>`, e.g. `Box<T>`)"
            ))
            .with_fixit(FixIt::safe(bracket_span, fixed, "use `<...>`")),
        );
        gs
    }

    /// Recover `struct Box[T]`: parse the bracketed names into real type
    /// parameters, then report the right syntax with an `<...>` fix.
    pub(crate) fn parse_misplaced_bracket_struct_generics(
        &mut self,
    ) -> Vec<zz_span_ast::ast::Ident> {
        let open = self.advance(); // `[`
        let mut gs = Vec::new();
        loop {
            if self.at(TokenKind::RBracket) || self.at(TokenKind::Eof) {
                break;
            }
            if !matches!(self.peek_kind(), TokenKind::Ident) {
                self.error_here(format!(
                    "expected type parameter name, found {}",
                    self.peek_kind().describe()
                ));
                self.skip_to_stmt_end();
                break;
            }
            gs.push(
                self.expect_ident()
                    .unwrap_or_else(|| dummy_ident(self.peek().span)),
            );
            if self.eat(TokenKind::Comma) {
                continue;
            }
            break;
        }
        let end = if self.eat(TokenKind::RBracket) {
            self.previous().span
        } else {
            self.error_missing_close("]", "expected `]` to close generic parameters", None);
            self.peek().span
        };
        let bracket_span = open.span.join(end);
        let fixed = format!(
            "<{}>",
            gs.iter()
                .map(|i| i.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.push_error(
            error_at(
                "type parameters are declared with `<T>`, not `[T]`",
                bracket_span,
            )
            .with_note(format!(
                "write `{fixed}` instead (`[T]` makes an array type, e.g. `[int]`; apply a generic type with `<T>`, e.g. `Box<T>`)"
            ))
            .with_fixit(FixIt::safe(bracket_span, fixed, "use `<...>`")),
        );
        gs
    }

    /// Parse `@name` / `@name(args)` decorators followed by `func`.
    ///
    /// Grammar: (`@` dotted_ident (`(` call_args `)`)? StmtEnd*)+ (`pub`)? `func`.
    /// `@link(...)` is NOT a decorator — it is handled before calling here.
    pub(crate) fn parse_decorated_func(&mut self, pub_: bool) -> Stmt {
        let mut decorators = self.parse_decorator_list();
        self.skip_stmt_ends();
        // `pub` may appear after the decorators: `@dec pub func f()`.
        let is_pub = if self.at(TokenKind::Pub) {
            self.advance();
            true
        } else {
            pub_
        };
        if self.peek_kind() != TokenKind::Func {
            self.error_here("expected `func` after decorator (e.g. `@dec func foo() { ... }`)");
            // Recover with an empty function so later passes terminate.
            let span = decorators
                .first()
                .map(|d: &Decorator| d.span)
                .unwrap_or_else(|| self.peek().span);
            return Stmt::Func {
                name: vec![String::new()],
                generics: Vec::new(),
                params: Vec::new(),
                ret: None,
                body: Block {
                    stmts: Vec::new(),
                    span,
                    node_id: self.node_id(),
                },
                span,
                node_id: self.node_id(),
                pub_: is_pub,
                decorators: Vec::new(),
            };
        }
        let mut stmt = self.parse_func(is_pub);
        if let Stmt::Func {
            decorators: ref mut slot,
            span: ref mut func_span,
            ..
        } = stmt
        {
            if !decorators.is_empty() {
                let first = decorators.first().unwrap().span;
                func_span.start = func_span.start.min(first.start);
            }
            *slot = std::mem::take(&mut decorators);
        }
        stmt
    }

    /// Parse `@dec` decorators followed by a declaration (`func`, `struct`,
    /// `enum`, `trait`, or `type`).
    ///
    /// Grammar: (`@` dotted_ident (`(` call_args `)`)? StmtEnd*)+ (`pub`)?
    /// (`func` | `struct` | `enum` | `trait` | `type`).
    ///
    /// `@link(...)` is NOT a decorator — it is handled before calling here.
    pub(crate) fn parse_decorated_stmt(&mut self, pub_: bool) -> Stmt {
        let mut decorators = self.parse_decorator_list();
        self.skip_stmt_ends();
        // `pub` may appear after the decorators: `@dec pub func f()`.
        let is_pub = if self.at(TokenKind::Pub) {
            self.advance();
            true
        } else {
            pub_
        };
        let stmt = match self.peek_kind() {
            TokenKind::Func => {
                let mut stmt = self.parse_func(is_pub);
                if let Stmt::Func {
                    decorators: ref mut slot,
                    span: ref mut func_span,
                    ..
                } = stmt
                {
                    if !decorators.is_empty() {
                        let first = decorators.first().unwrap().span;
                        func_span.start = func_span.start.min(first.start);
                    }
                    *slot = std::mem::take(&mut decorators);
                }
                stmt
            }
            TokenKind::Struct => {
                let mut stmt = self.parse_struct(is_pub);
                if let Stmt::Struct {
                    decorators: ref mut slot,
                    ..
                } = stmt
                {
                    *slot = std::mem::take(&mut decorators);
                }
                stmt
            }
            TokenKind::Trait => {
                let mut stmt = self.parse_trait(is_pub);
                if let Stmt::Trait {
                    decorators: ref mut slot,
                    ..
                } = stmt
                {
                    *slot = std::mem::take(&mut decorators);
                }
                stmt
            }
            TokenKind::Ident if self.at_enum_start() => {
                let mut stmt = self.parse_enum(is_pub);
                if let Stmt::Enum {
                    decorators: ref mut slot,
                    ..
                } = stmt
                {
                    *slot = std::mem::take(&mut decorators);
                }
                stmt
            }
            TokenKind::Ident if self.at_type_alias_start() => {
                let mut stmt = self.parse_type_alias(is_pub);
                if let Stmt::TypeAlias {
                    decorators: ref mut slot,
                    ..
                } = stmt
                {
                    *slot = std::mem::take(&mut decorators);
                }
                stmt
            }
            other => {
                self.error_here(format!(
                    "expected `func`, `struct`, `enum`, `trait`, or `type` after decorator, found {other:?}"
                ));
                // Recover with an empty function so later passes terminate.
                let span = decorators
                    .first()
                    .map(|d: &Decorator| d.span)
                    .unwrap_or_else(|| self.peek().span);
                Stmt::Func {
                    name: vec![String::new()],
                    generics: Vec::new(),
                    params: Vec::new(),
                    ret: None,
                    body: Block {
                        stmts: Vec::new(),
                        span,
                        node_id: self.node_id(),
                    },
                    span,
                    node_id: self.node_id(),
                    pub_: is_pub,
                    decorators: Vec::new(),
                }
            }
        };
        stmt
    }

    /// Parse one or more `@path` / `@path(args)` lines. The caller must have
    /// excluded `@link(...)`. Each decorator must start at `At`; blank lines
    /// (StmtEnd) between decorators are skipped.
    fn parse_decorator_list(&mut self) -> Vec<Decorator> {
        let mut out = Vec::new();
        while self.at(TokenKind::At) {
            let at_tok = self.advance();
            // `parse_dotted_ident` emits its own diagnostic on failure.
            let path = self.parse_dotted_ident();
            let (args, named, end) = if self.eat(TokenKind::LParen) {
                let (args, named) = self.parse_call_args();
                let end = if self.eat_close(TokenKind::RParen) {
                    self.previous().span
                } else {
                    self.error_missing_close(
                        ")",
                        "expected `)` to close decorator arguments",
                        None,
                    );
                    self.peek().span
                };
                (args, named, end)
            } else {
                (Vec::new(), Vec::new(), self.previous().span)
            };
            out.push(Decorator {
                path,
                args,
                named,
                span: at_tok.span.join(end),
            });
            self.skip_stmt_ends();
            // A second `@` continues the list; anything else ends it.
            if !self.at(TokenKind::At) {
                break;
            }
        }
        out
    }

    pub(crate) fn parse_param_list(&mut self) -> Vec<Param> {
        let mut params = Vec::new();
        if self.at(TokenKind::RParen) || self.at(TokenKind::Pipe) {
            return params;
        }
        loop {
            let name = self
                .expect_ident()
                .unwrap_or_else(|| dummy_ident(self.peek().span));
            let ty = if self.eat(TokenKind::Colon) {
                Some(self.parse_type())
            } else {
                None
            };
            // Default parameter value: `param: type = expr` or `param = expr`.
            let default = if self.eat(TokenKind::Assign) {
                Some(Box::new(self.parse_expr()))
            } else {
                None
            };
            let mut span = name
                .span
                .join(ty.as_ref().map(|t| t.span).unwrap_or(name.span));
            if let Some(ref d) = default {
                span = span.join(d.span());
            }
            params.push(Param {
                name,
                ty,
                default,
                span,
            });
            if self.eat(TokenKind::Comma) {
                // Trailing comma: `func f(a: int, b: int,)` ends the list.
                if self.at(TokenKind::RParen) {
                    break;
                }
                continue;
            }
            break;
        }
        params
    }

    pub(crate) fn parse_block(&mut self) -> Block {
        let lbrace = self.peek().clone();
        self.skip_stmt_ends();
        if !self.eat(TokenKind::LBrace) {
            self.error_here("expected `{` to start block");
        } else {
            self.push_delim(TokenKind::LBrace, lbrace.span);
        }
        self.block_depth += 1;
        let stmts = self.parse_stmt_list(TokenKind::RBrace);
        self.block_depth -= 1;
        let end = if self.eat(TokenKind::RBrace) {
            let rbrace = self.previous().span;
            self.pop_delim(TokenKind::RBrace, rbrace);
            rbrace
        } else {
            self.peek().span
        };
        Block {
            stmts,
            span: lbrace.span.join(end),
            node_id: self.node_id(),
        }
    }
}

fn dummy_ident(span: Span) -> Ident {
    Ident {
        name: String::new(),
        span,
    }
}

/// Extend a statement's span to include the leading `pub` keyword so the
/// `pub_` flag and the span always agree (the formatter relies on it when
/// re-emitting `pub`).
fn pub_started(stmt: Stmt, pub_span: Span) -> Stmt {
    let span = |s: &mut Span| {
        if s.start > pub_span.start {
            s.start = pub_span.start;
        }
    };
    match stmt {
        Stmt::Decl {
            ty,
            name,
            value,
            span: mut sp,
            pub_,
            is_const,
            is_state,
            node_id,
        } => {
            span(&mut sp);
            Stmt::Decl {
                ty,
                name,
                value,
                span: sp,
                pub_,
                is_const,
                is_state,
                node_id,
            }
        }
        Stmt::Import {
            path,
            alias,
            items,
            span: mut sp,
            pub_,
            node_id,
        } => {
            span(&mut sp);
            Stmt::Import {
                path,
                alias,
                items,
                span: sp,
                pub_,
                node_id,
            }
        }
        Stmt::Func {
            name,
            generics,
            params,
            ret,
            body,
            span: mut sp,
            pub_,
            decorators,
            node_id,
        } => {
            span(&mut sp);
            Stmt::Func {
                name,
                generics,
                params,
                ret,
                body,
                span: sp,
                pub_,
                decorators,
                node_id,
            }
        }
        Stmt::Struct {
            name,
            generics,
            fields,
            span: mut sp,
            pub_,
            decorators,
            node_id,
        } => {
            span(&mut sp);
            Stmt::Struct {
                name,
                generics,
                fields,
                span: sp,
                pub_,
                decorators,
                node_id,
            }
        }
        Stmt::Impl {
            name,
            generics,
            methods,
            span: mut sp,
            pub_,
            trait_name,
            node_id,
        } => {
            span(&mut sp);
            Stmt::Impl {
                name,
                generics,
                methods,
                span: sp,
                pub_,
                trait_name,
                node_id,
            }
        }
        other => other,
    }
}

#[cfg(test)]
mod import_segment_tests {
    use super::*;
    use crate::parse;

    fn import_of(src: &str) -> (Vec<String>, Option<String>) {
        let parsed = parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors for {src:?}: {:?}",
            parsed.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
        let [stmt] = &parsed.program.stmts[..] else {
            panic!("expected one stmt for {src:?}");
        };
        let Stmt::Import { path, alias, .. } = stmt else {
            panic!("expected import for {src:?}");
        };
        (path.clone(), alias.clone())
    }

    #[test]
    fn hyphen_segments_parse() {
        // #486: `-` joins import path segments.
        assert_eq!(
            import_of("import faker-locales.ar as ar"),
            (
                vec!["faker-locales".to_string(), "ar".to_string()],
                Some("ar".to_string())
            )
        );
        assert_eq!(
            import_of("import my-app"),
            (vec!["my-app".to_string()], None)
        );
    }

    #[test]
    fn plain_idents_unchanged() {
        assert_eq!(
            import_of("import std.http"),
            (vec!["std".to_string(), "http".to_string()], None)
        );
    }

    #[test]
    fn node_ids_are_nonzero_and_unique() {
        use zz_span_ast::ast::{Expr, Stmt};
        let parsed = parse("x := 1 + 2");
        assert!(parsed.errors.is_empty());
        let Some(Stmt::Decl {
            value:
                Expr::Binary {
                    left,
                    right,
                    node_id,
                    ..
                },
            node_id: decl_id,
            ..
        }) = parsed.program.stmts.first()
        else {
            panic!(
                "expected decl with binary value: {:?}",
                parsed.program.stmts
            );
        };
        let (Expr::Int { node_id: l, .. }, Expr::Int { node_id: r, .. }) =
            (left.as_ref(), right.as_ref())
        else {
            panic!("expected int literals");
        };
        let ids = [*decl_id, *node_id, *l, *r];
        assert!(
            ids.iter().all(|id| id.0 != 0),
            "synthetic id leaked: {ids:?}"
        );
        for i in 0..ids.len() {
            for j in i + 1..ids.len() {
                assert_ne!(ids[i], ids[j], "duplicate node id: {ids:?}");
            }
        }
    }

    #[test]
    fn minus_outside_imports_stays_subtraction() {
        // `a - b` must not lex/parse as a hyphenated name.
        let parsed = parse("x := a - b");
        assert!(
            parsed.errors.is_empty(),
            "subtraction must still parse: {:?}",
            parsed.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
    }
}
