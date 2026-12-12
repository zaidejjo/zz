//! Error recovery and helper functions.

use zz_diag::{error_at, FixIt, RawDiag};
use zz_lexer::token::{Token, TokenKind};
use zz_span_ast::Span;

use super::Parser;

/// Hard cap on diagnostics recorded by one parse.
///
/// Recovery bugs (a loop that re-reports the same token) used to allocate
/// until the process OOM'd. Once the cap is hit the parser records one
/// "too many errors" diagnostic and jumps to Eof, so the failure is bounded
/// and fast instead of fatal.
pub(crate) const MAX_PARSE_ERRORS: usize = 1000;

impl<'a> Parser<'a> {
    // --- helpers ----------------------------------------------------------

    /// Record one diagnostic, enforcing [`MAX_PARSE_ERRORS`].
    ///
    /// At the cap we push a single "aborting parse" diagnostic, set
    /// `aborted`, and move the cursor to the Eof token. Every enclosing
    /// parse loop breaks on Eof, so the parse unwinds immediately. Later
    /// diagnostics are dropped — they are fallout of the same recovery
    /// failure and no consumer reads thousands of errors.
    pub(crate) fn push_error(&mut self, diag: RawDiag) {
        if self.aborted {
            return;
        }
        if self.errors.len() >= MAX_PARSE_ERRORS {
            self.aborted = true;
            self.errors.push(error_at(
                format!("too many errors ({MAX_PARSE_ERRORS}); aborting parse"),
                self.peek().span,
            ));
            self.pos = self.toks.len().saturating_sub(1);
            return;
        }
        self.errors.push(diag);
    }

    /// Guarantee forward progress after a recovery attempt.
    ///
    /// Skip helpers stop on sync tokens (close brackets, Eof) that the
    /// caller may not handle, so `error_here(..); skip_*(); continue;` can
    /// spin forever. If nothing was consumed since `before`, force-consume
    /// one token.
    pub(crate) fn ensure_progress(&mut self, before: usize) {
        if self.pos == before && !self.at(TokenKind::Eof) {
            self.advance();
        }
    }

    pub(crate) fn expect_ident(&mut self) -> Option<zz_span_ast::ast::Ident> {
        if self.at(TokenKind::Ident) {
            let tok = self.advance();
            Some(zz_span_ast::ast::Ident {
                name: tok.text.into_owned(),
                span: tok.span,
            })
        } else {
            self.error_here(format!(
                "expected identifier, found {}",
                self.peek_kind().describe()
            ));
            None
        }
    }

    pub(crate) fn error_here(&mut self, msg: impl Into<String>) -> Span {
        let span = self.peek().span;
        self.push_error(error_at(msg, span));
        span
    }

    /// Missing-closer error with an insert fix at the current token
    /// ("expected `)` to close call — add it here"). The message stays
    /// byte-identical to the plain form; only the fix is added.
    ///
    /// If `open_span` is provided, the diagnostic points at the opening
    /// delimiter (e.g. `foo(` in `foo(1, 2`) instead of the recovery token.
    pub(crate) fn error_missing_close(
        &mut self,
        close: &str,
        msg: impl Into<String>,
        open_span: Option<Span>,
    ) -> Span {
        let span = open_span.unwrap_or_else(|| self.peek().span);
        let at = Span::new(span.start, span.start);
        self.push_error(error_at(msg, span).with_fixit(FixIt::safe(
            at,
            close,
            format!("add `{close}` here"),
        )));
        span
    }

    /// Stray-closer error with a delete fix ("unexpected `}` ... — remove
    /// it"). Consumes the bracket so parsing continues after it.
    pub(crate) fn error_stray_close(&mut self, close: TokenKind) -> Span {
        let span = self.peek().span;
        self.push_error(
            error_at(
                format!(
                    "unexpected `{}` with no matching opening — remove it",
                    close.describe()
                ),
                span,
            )
            .with_fixit(FixIt::safe(span, "", "remove this bracket")),
        );
        self.advance();
        span
    }

    /// True when the current token is a closing bracket.
    pub(crate) fn at_close(&self) -> bool {
        matches!(
            self.peek_kind(),
            TokenKind::RParen | TokenKind::RBrace | TokenKind::RBracket
        )
    }

    pub(crate) fn skip_stmt_ends(&mut self) {
        while self.at(TokenKind::StmtEnd) {
            self.advance();
        }
    }

    pub(crate) fn skip_to_stmt_end(&mut self) {
        // Stop at closing brackets as well as statement ends: a `}` may
        // close the enclosing block (swallowing it here orphans the block
        // and cascades into a bogus "unclosed" error), and stray `)`/`]`
        // get their own "remove it" diagnostic from the statement loop.
        while !self.at(TokenKind::StmtEnd) && !self.at(TokenKind::Eof) && !self.at_close() {
            self.advance();
        }
    }

    pub(crate) fn skip_to_rbrace(&mut self) {
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            self.advance();
        }
    }

    /// Skip tokens until a call-argument boundary: `,` or `)` at delimiter
    /// depth 0, `StmtEnd`, or `Eof`. Used after a call argument fails to
    /// parse so one broken argument does not cascade into every following
    /// token of the call. The boundary token is left unconsumed for the
    /// caller (comma is eaten by the argument loop, `)` by `eat_close`).
    pub(crate) fn skip_to_call_arg_end(&mut self) {
        let mut depth = 0u32;
        loop {
            match self.peek_kind() {
                TokenKind::Comma | TokenKind::StmtEnd | TokenKind::Eof => break,
                TokenKind::LParen | TokenKind::LBrace | TokenKind::LBracket => {
                    depth += 1;
                    self.advance();
                }
                TokenKind::RParen | TokenKind::RBrace | TokenKind::RBracket => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                    self.advance();
                }
                _ => {
                    self.advance();
                }
            }
        }
    }

    /// True when a `.name` continuation at the cursor is really the next
    /// match arm (`... .err(_) => ...`): an `Arrow` awaits at bracket
    /// depth 0 before any terminator. Neither `=>` nor `->` can continue
    /// an expression, so refusing the chain here is always correct —
    /// without it the arm boundary is eaten and the user gets a cascade
    /// (`_` invalid, expected `,`/`}`, stray `}`) instead of one error.
    pub(crate) fn dot_starts_match_arm(&self) -> bool {
        debug_assert!(self.at(TokenKind::Dot));
        let mut depth = 0u32;
        // Skip the `.name` pair itself; scan what follows it.
        let mut i = 2usize;
        loop {
            match self.peek_kind_at(i) {
                TokenKind::Arrow if depth == 0 => return true,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                }
                TokenKind::StmtEnd | TokenKind::Comma | TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
            // Terminators always arrive first in real code; the cap only
            // guards pathological token runs without them.
            if i > 512 {
                return false;
            }
        }
    }

    pub(crate) fn peek(&self) -> &Token<'a> {
        &self.toks[self.pos]
    }

    pub(crate) fn peek_kind(&self) -> TokenKind {
        self.toks[self.pos].kind
    }

    pub(crate) fn peek_kind_at(&self, offset: usize) -> TokenKind {
        self.toks
            .get(self.pos + offset)
            .map(|t| t.kind)
            .unwrap_or(TokenKind::Eof)
    }

    pub(crate) fn at_ident(&self, name: &str) -> bool {
        self.at(TokenKind::Ident) && self.peek().text == name
    }

    pub(crate) fn at(&self, kind: TokenKind) -> bool {
        self.peek_kind() == kind
    }

    pub(crate) fn advance(&mut self) -> Token<'a> {
        // Clone without allocating: `text` is usually a borrowed source
        // slice (`Cow::Borrowed` clones as a pointer copy) and the parser
        // never reads `leading` trivia, so it is dropped instead of cloned
        // (saves one Vec allocation per consumed token).
        let src = &self.toks[self.pos];
        let tok = Token {
            kind: src.kind,
            text: src.text.clone(),
            span: src.span,
            leading: Vec::new(),
        };
        if self.pos + 1 < self.toks.len() {
            self.pos += 1;
        }
        tok
    }

    pub(crate) fn previous(&self) -> &Token<'a> {
        &self.toks[self.pos.saturating_sub(1)]
    }

    pub(crate) fn eat(&mut self, kind: TokenKind) -> bool {
        if self.at(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// Consume a `>` closing a `<...>` type-argument list, splitting a
    /// `>>` (`Shr`) token when nested generics close together:
    /// `Option<Option<int>>` lexes the end as one `Shr`, which closes
    /// the inner list and banks one owed `>` (via `pending_gt`) for the
    /// outer list. Arbitrary depth works: each split banks one close.
    pub(crate) fn eat_gt_close(&mut self) -> bool {
        if self.pending_gt > 0 {
            self.pending_gt -= 1;
            return true;
        }
        if self.eat(TokenKind::Gt) {
            return true;
        }
        if self.eat(TokenKind::Shr) {
            self.pending_gt += 1;
            return true;
        }
        false
    }

    /// Consume a closing delimiter, skipping statement terminators first so
    /// multi-line calls/expressions like `f(\n  a\n)` parse.
    pub(crate) fn eat_close(&mut self, kind: TokenKind) -> bool {
        self.skip_stmt_ends();
        self.eat(kind)
    }
}
