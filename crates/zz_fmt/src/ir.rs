//! AST → Doc lowering.
//!
//! Strategy: walk the AST recursively. Each AST construct emits
//! its own tokens (for trivia preservation) using AST-aware
//! spacing. This avoids the token-level heuristic mess entirely:
//! the AST knows whether `(...)` is a function call (tight), `[...]`
//! is a list literal (tight), `{...}` is a dict/struct (tight),
//! `{...}` is an f-string interpolation (tight), `{...}` is a
//! function body (block with newlines), etc.

use crate::config::{FmtConfig, LineEnding, SemiStyle, TrailingComma};
use crate::doc::Doc;
use crate::printer::Eol;
use crate::trivia::{classify, ClassifiedKind, ClassifiedTrivia};
use std::borrow::Cow;
use zz_frontend::ast::*;
use zz_frontend::lexer::lex;
use zz_frontend::span::Span;
use zz_frontend::token::{Token, TokenKind};

#[derive(Debug, Clone)]
struct Annotated {
    start: u32,
    end: u32,
    kind: TokenKind,
    leading: Vec<ClassifiedTrivia>,
    is_newline: bool,
}

fn annotate(source: &str) -> Vec<Annotated> {
    lex(source)
        .tokens
        .into_iter()
        .map(|t: Token| {
            let text = &source[t.span.start as usize..t.span.end as usize];
            Annotated {
                start: t.span.start,
                end: t.span.end,
                kind: t.kind,
                leading: classify(&t.leading, true),
                is_newline: text == "\n",
            }
        })
        .collect()
}

fn detect_eol(source: &str, line_ending: LineEnding) -> Eol {
    match line_ending {
        LineEnding::Lf => Eol::Lf,
        LineEnding::Crlf => Eol::Crlf,
        LineEnding::Auto => {
            if source.contains("\r\n") {
                Eol::Crlf
            } else {
                Eol::Lf
            }
        }
    }
}

fn token_index_at_or_after(toks: &[Annotated], byte: u32) -> usize {
    let mut lo = 0usize;
    let mut hi = toks.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if toks[mid].start < byte {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo.min(toks.len())
}

/// Every comment in the source, in source order.
///
/// A comment lives in the *leading* trivia of the token that follows it,
/// so walking the tokens in order collects every comment exactly once.
fn collect_comments(toks: &[Annotated]) -> Vec<ClassifiedTrivia> {
    let mut out = Vec::new();
    for t in toks {
        for c in &t.leading {
            if c.is_comment() {
                out.push(c.clone());
            }
        }
    }
    out
}

pub fn lower_program<'src>(
    program: &Program,
    source: &'src str,
    config: &crate::config::FmtConfig,
) -> (Doc<'src>, Eol) {
    let toks = annotate(source);
    let eol = detect_eol(source, config.line_ending);
    let pipe_starts: Vec<u32> = toks
        .iter()
        .filter(|t| t.kind == TokenKind::PipeGt)
        .map(|t| t.start)
        .collect();
    // sqlz! macros desugar to Call nodes; re-emitting structurally would
    // lose the `!` token, so render verbatim like pipelines.
    let bang_starts: Vec<u32> = toks
        .iter()
        .filter(|t| t.kind == TokenKind::Bang)
        .map(|t| t.start)
        .collect();
    let mut ctx = Ctx {
        source,
        toks: &toks,
        out: Vec::new(),
        consecutive_nls: 0,
        pipe_starts,
        bang_starts,
        config,
        skip_next: false,
        emitted_comments: std::collections::HashSet::new(),
        comments: collect_comments(&toks),
    };

    // Imports are hoisted to the top of the file, sorted with the
    // standard library group first (`std.*`, alphabetical) then external
    // packages (alphabetical), separated by a blank line — goimports/isort
    // style. Everything else keeps its source order.
    // Import gaps that span code (interleaved `import` after statements)
    // must NOT leak newlines into the import group: imports are separated
    // by exactly one newline, with one blank line after the group.
    // Attached `//` docs move with their import (looked up by span).
    let (mut imports, _): (Vec<&Stmt>, Vec<&Stmt>) = program
        .stmts
        .iter()
        .partition(|s| matches!(s, Stmt::Import { .. }));
    // Stable sort: equal keys keep source order (deterministic output).
    // `sort_by_key` evaluates each key once (no repeated path joins).
    imports.sort_by_key(|s| import_sort_key(s));
    // Byte offset of the earliest import: the file-header gap (comments
    // before any import) belongs to the group, regardless of sort order.
    let header_end: u32 = imports.iter().map(|s| s.span().start).min().unwrap_or(0);
    let mut prev_group: Option<bool> = None;
    for (i, stmt) in imports.iter().enumerate() {
        let span = stmt.span();
        if i == 0 {
            ctx.emit_gap(0, header_end);
            if span.start != header_end {
                // First in *sorted* order but hoisted from later in the
                // file: its attached `//` docs are not in the header gap
                // (which ends at the earliest import), so emit them here.
                // When the first sorted import is also first in source,
                // the gap already covered them — skip to avoid duplication.
                ctx.emit_attached_import_comments(span.start);
            }
        } else {
            // End the previous import line first so attached comments
            // start on their own line (not trailing the previous import).
            ctx.hard_line();
            ctx.consecutive_nls = 1;
            let group = is_std_import(stmt);
            if prev_group != Some(group) {
                // Blank line between the std group and the external group.
                ctx.hard_line();
            }
            // Hoisted import: emit comments immediately attached to it
            // (e.g. `// docs` on the line(s) directly above the import),
            // which live on preceding StmtEnd tokens, not on the `import`
            // token itself. This prevents dropped-comment verification
            // failures when imports move to the top.
            ctx.emit_attached_import_comments(span.start);
        }
        ctx.emit_boundary_comments(span.start);
        ctx.emit_stmt(stmt);
        prev_group = Some(is_std_import(stmt));
    }
    if !imports.is_empty() {
        ctx.ensure_blank_line();
    }

    // The rest pass keeps source order; the "gap before" each statement is
    // the source end of its immediate predecessor (import or not), so
    // comments between interleaved imports and code survive the hoist.
    let mut rest: Vec<(u32, &Stmt)> = Vec::new();
    let mut prev: u32 = 0;
    for stmt in &program.stmts {
        let span = stmt.span();
        if matches!(stmt, Stmt::Import { .. }) {
            prev = span.end;
        } else {
            rest.push((prev, stmt));
            prev = span.end;
        }
    }

    let mut prev_was_def = !imports.is_empty();
    for &(gap_from, stmt) in &rest {
        ctx.emit_gap(gap_from, stmt.span().start);
        ctx.emit_boundary_comments(stmt.span().start);
        let is_def = is_toplevel_def(stmt);
        if prev_was_def && is_def {
            // Exactly one blank line between top-level definitions.
            ctx.ensure_blank_line();
        }
        ctx.emit_stmt(stmt);
        prev_was_def = is_def;
    }
    // Trivia after the last statement (trailing comments).
    if let Some((_, last)) = rest.last() {
        ctx.emit_gap(last.span().end, source.len() as u32);
    } else if rest.is_empty() && imports.is_empty() {
        // File contains only comments (no statements): preserve them all.
        ctx.emit_gap(0, source.len() as u32);
    }
    (Doc::Concat(ctx.out), eol)
}

/// True for top-level statements that the canonical style separates with
/// exactly one blank line.
fn is_toplevel_def(stmt: &Stmt) -> bool {
    matches!(
        stmt,
        Stmt::Func { .. }
            | Stmt::Struct { .. }
            | Stmt::TypeAlias { .. }
            | Stmt::Impl { .. }
            | Stmt::Trait { .. }
    )
}

struct Ctx<'src, 'a> {
    source: &'src str,
    toks: &'a [Annotated],
    out: Vec<Doc<'src>>,
    consecutive_nls: usize,
    pipe_starts: Vec<u32>,
    bang_starts: Vec<u32>,
    config: &'a FmtConfig,
    /// When true, the next statement should be emitted verbatim (not
    /// structurally reformatted). Set by `// fmt: skip` comment.
    skip_next: bool,
    /// Spans of comments already emitted. Import sorting reorders
    /// statements, so an attached-docs walk can rediscover comments the
    /// header gap already emitted — the set keeps each comment exactly
    /// once (idempotence + no duplication).
    emitted_comments: std::collections::HashSet<(u32, u32)>,
    /// Every comment in the source, sorted by start offset.
    ///
    /// The structural emitter only walks trivia at statement boundaries,
    /// so a comment inside a literal (`[1, // one\n 2]`) or a field list
    /// used to be dropped — the file then failed the post-format
    /// verification ("comment dropped") and could not be formatted at all
    /// (#587). This index lets the emitter find those comments and place
    /// them, and lets the statement-level safety net notice a comment it
    /// could not place.
    comments: Vec<ClassifiedTrivia>,
}

impl<'src, 'a> Ctx<'src, 'a> {
    fn text<S: AsRef<str>>(&mut self, t: S) {
        self.consecutive_nls = 0;
        self.out
            .push(Doc::text_owned(Cow::Owned(t.as_ref().to_string())));
    }

    fn space(&mut self) {
        self.consecutive_nls = 0;
        self.out.push(Doc::Text(" "));
    }

    /// Emit an exact source slice verbatim (zero-copy borrow).
    ///
    /// Used for **all string literals** (`"..."`, `"""..."""`, interpolated
    /// strings): string contents, escapes (`\x0a`, `\n`), `{expr}`
    /// interpolations and multiline layouts are immutable raw tokens and
    /// must never be re-synthesized. The `Span` comes from the AST node,
    /// which covers the full literal including its delimiters.
    fn emit_raw(&mut self, span: Span) {
        let s = span.start as usize;
        let e = (span.end as usize).min(self.source.len());
        if e > s {
            self.consecutive_nls = 0;
            self.out.push(Doc::Text(&self.source[s..e]));
        }
    }

    fn hard_line(&mut self) {
        self.consecutive_nls += 1;
        // When collapse_blank_lines is false, preserve all blank lines.
        if self.config.collapse_blank_lines && self.consecutive_nls > 2 {
            return;
        }
        self.out.push(Doc::hard_line());
    }

    /// Push hard lines until exactly one blank line separates the previous
    /// output from the next statement.
    fn ensure_blank_line(&mut self) {
        if self.config.collapse_blank_lines {
            while self.consecutive_nls < 2 {
                self.hard_line();
            }
        }
    }

    /// Ensure a single space separates trailing comments from preceding
    /// code (`x := 1// c` -> `x := 1 // c`). Standalone comments that
    /// already start on a fresh line (last output is a newline) need no
    /// space. Inspects the last emitted Doc without rendering.
    fn ensure_space_before_comment(&mut self) {
        let need_space = match self.out.last() {
            None => false,
            Some(Doc::HardLine) => false,
            Some(Doc::Text(t)) => !t.is_empty() && !t.ends_with('\n') && !t.ends_with(' '),
            Some(Doc::TextOwned(t)) => !t.is_empty() && !t.ends_with('\n') && !t.ends_with(' '),
            // After Indent/Group/Concat the true suffix is inside; be
            // conservative and add a space — an extra space before a
            // comment never changes semantics and keeps idempotence
            // (the second pass sees the space and adds none).
            Some(_) => true,
        };
        if need_space {
            self.out.push(Doc::Text(" "));
            self.consecutive_nls = 0;
        }
    }

    fn emit_trivia(&mut self, c: &ClassifiedTrivia) {
        match &c.kind {
            ClassifiedKind::Spacing(_) => {
                // Drop inline whitespace; spacing is handled by the
                // AST-aware emitter.
            }
            ClassifiedKind::BlankLine { count } => {
                let n = (*count).min(2);
                for _ in 0..n {
                    self.hard_line();
                }
            }
            ClassifiedKind::Newline => {
                if self.consecutive_nls < 2 {
                    self.hard_line();
                }
            }
            // Lossless: comments re-emit byte-for-byte from the original
            // source slice. Never normalize spacing (`//hello` stays
            // `//hello`), never re-wrap block comments.
            ClassifiedKind::Line(_) | ClassifiedKind::Doc(_) | ClassifiedKind::Block(_) => {
                self.check_fmt_skip(c);
                self.emit_comment_trivia(c);
            }
        }
    }

    /// Emit one comment's raw text and record its span as emitted.
    fn emit_comment_trivia(&mut self, c: &ClassifiedTrivia) {
        self.emitted_comments.insert((c.start, c.end));
        self.ensure_space_before_comment();
        let s = c.start as usize;
        let e = (c.end as usize).min(self.source.len());
        if e > s {
            self.out
                .push(Doc::text_owned(Cow::Owned(self.source[s..e].to_string())));
            self.consecutive_nls = 0;
        } else {
            // Fallback: classified text without a usable span
            // (whitespace-derived). Emit the stored raw text.
            let raw = match &c.kind {
                ClassifiedKind::Line(t) | ClassifiedKind::Doc(t) | ClassifiedKind::Block(t) => {
                    t.clone()
                }
                _ => String::new(),
            };
            if !raw.is_empty() {
                self.out.push(Doc::text_owned(Cow::Owned(raw)));
                self.consecutive_nls = 0;
            }
        }
        // Check if this is a `// fmt: skip` marker that should cause the
        // next statement to be emitted verbatim.
        self.check_fmt_skip(c);
    }

    /// Check if a comment is `// fmt: skip` and mark the next statement
    /// to be emitted verbatim instead of structurally reformatted.
    ///
    /// Only line comments (`//`) are considered; `/* */` block comments
    /// and doc comments (`///`) are ignored. The comment text must match
    /// `// fmt: skip` after trimming leading `// ` and whitespace.
    fn check_fmt_skip(&mut self, c: &ClassifiedTrivia) {
        let ClassifiedKind::Line(text) = &c.kind else {
            return;
        };
        // Strip the leading `// ` and any surrounding whitespace.
        let trimmed = text.trim_start().strip_prefix("//").unwrap_or(text).trim();
        if trimmed == "fmt: skip" {
            self.skip_next = true;
        }
    }

    /// Emit one comment unless its span was already emitted (import
    /// sorting can rediscover header comments via multiple walks).
    /// Returns true when the comment was actually emitted.
    fn emit_comment_once(&mut self, c: &ClassifiedTrivia) -> bool {
        if self.emitted_comments.contains(&(c.start, c.end)) {
            return false;
        }
        self.emit_comment_trivia(c);
        true
    }

    /// The comments whose text starts in `(start, end)`.
    ///
    /// A comment between two list items lives in the leading trivia of the
    /// token that follows it, so the *text* position (not the token
    /// position) decides which gap it belongs to.
    fn comments_between(&self, start: u32, end: u32) -> Vec<ClassifiedTrivia> {
        if end <= start {
            return Vec::new();
        }
        let lo = self.comments.partition_point(|c| c.start <= start);
        let hi = self.comments.partition_point(|c| c.start < end);
        self.comments[lo..hi].to_vec()
    }

    /// Does this comment continue the line of the item that precedes it?
    ///
    /// A comment is "trailing" when nothing between the previous item and
    /// the comment breaks the line; otherwise it sits on its own line.
    fn comment_is_trailing(&self, prev_end: u32, c: &ClassifiedTrivia) -> bool {
        let from = (prev_end as usize).min(self.source.len());
        let to = (c.start as usize).min(self.source.len());
        if to < from {
            return false;
        }
        !self.source[from..to].contains('\n')
    }

    /// Emit a comment on a line of its own.
    fn emit_comment_own_line(&mut self, c: &ClassifiedTrivia) {
        self.out.push(Doc::hard_line());
        self.consecutive_nls = 1;
        self.emit_comment_once(c);
        self.out.push(Doc::hard_line());
        self.consecutive_nls = 1;
    }

    /// Emit a comment at the end of the current line.
    fn emit_comment_trailing(&mut self, c: &ClassifiedTrivia) {
        self.emit_comment_once(c);
    }

    /// Emit a comment's raw text — no spacing around it — and mark it as
    /// emitted.
    ///
    /// Used where the caller controls the line break (a stacked list
    /// item, a match arm): the comment must start exactly at the line's
    /// indentation.
    fn emit_comment_text(&mut self, c: &ClassifiedTrivia) {
        if self.emitted(c) {
            return;
        }
        self.emitted_comments.insert((c.start, c.end));
        let s = c.start as usize;
        let e = (c.end as usize).min(self.source.len());
        if e > s {
            self.out
                .push(Doc::text_owned(Cow::Owned(self.source[s..e].to_string())));
            self.consecutive_nls = 0;
        }
    }

    /// Is there a comment inside `span` that was not emitted yet?
    fn has_unemitted_comment(&self, span: Span) -> bool {
        self.comments
            .iter()
            .any(|c| c.start >= span.start && c.end <= span.end && !self.emitted(c))
    }

    /// Mark every comment inside `span` as emitted.
    fn mark_comments_emitted(&mut self, span: Span) {
        for c in &self.comments {
            if c.start >= span.start && c.end <= span.end {
                self.emitted_comments.insert((c.start, c.end));
            }
        }
    }

    fn emitted(&self, c: &ClassifiedTrivia) -> bool {
        self.emitted_comments.contains(&(c.start, c.end))
    }

    /// End offset of the `(`/`[`/`{` token that opens the construct the
    /// item at `byte` belongs to — the nearest opening delimiter before
    /// the item.
    fn open_delim_end_before(&self, byte: u32) -> Option<u32> {
        let mut idx = token_index_at_or_after(self.toks, byte);
        while idx > 0 {
            idx -= 1;
            let t = &self.toks[idx];
            if t.start >= byte {
                continue;
            }
            if matches!(
                t.kind,
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace
            ) {
                return Some(t.end);
            }
        }
        None
    }

    /// Start offset of the `)`/`]`/`}` token that closes the construct the
    /// item ending at `byte` belongs to — the nearest closing delimiter
    /// after the item.
    fn close_delim_start_after(&self, byte: u32) -> Option<u32> {
        let mut idx = token_index_at_or_after(self.toks, byte);
        while idx < self.toks.len() {
            let t = &self.toks[idx];
            if t.start < byte {
                idx += 1;
                continue;
            }
            if matches!(
                t.kind,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace
            ) {
                return Some(t.start);
            }
            // A different token kind: keep looking, but stop at the
            // statement end so a stray `}` from an enclosing block is not
            // mistaken for this construct's closer.
            if t.kind == TokenKind::StmtEnd {
                return None;
            }
            idx += 1;
        }
        None
    }

    /// Does a comma follow the last item before the closing delimiter?
    fn has_trailing_comma(&self, item_end: u32, close_start: u32) -> bool {
        let mut idx = token_index_at_or_after(self.toks, item_end);
        while idx < self.toks.len() {
            let t = &self.toks[idx];
            if t.start >= close_start {
                break;
            }
            if t.kind == TokenKind::Comma {
                return true;
            }
            idx += 1;
        }
        false
    }

    /// Split the comments of one gap into the ones that continue the
    /// previous item's line and the ones that sit on their own line.
    fn split_gap_comments(
        &self,
        start: u32,
        end: u32,
    ) -> (Vec<ClassifiedTrivia>, Vec<ClassifiedTrivia>) {
        let mut trailing = Vec::new();
        let mut own_line = Vec::new();
        for c in self.comments_between(start, end) {
            if self.comment_is_trailing(start, &c) {
                trailing.push(c);
            } else {
                own_line.push(c);
            }
        }
        (trailing, own_line)
    }

    /// Classify the comments of every gap of a list.
    ///
    /// `gaps[i]` holds the gap *before* item `i` (the first gap is the
    /// one after the opening delimiter); `gaps[items.len()]` holds the gap
    /// after the last item. Each gap is split into the comments that
    /// continue the previous line and the comments that sit on a line of
    /// their own.
    fn gap_comments(
        &self,
        items: &[Span],
        open_end: u32,
        close_start: u32,
    ) -> Vec<(Vec<ClassifiedTrivia>, Vec<ClassifiedTrivia>)> {
        let mut gaps = Vec::with_capacity(items.len() + 1);
        let mut prev_end = open_end;
        for item in items {
            gaps.push(self.split_gap_comments(prev_end, item.start));
            prev_end = item.end;
        }
        gaps.push(self.split_gap_comments(prev_end, close_start));
        gaps
    }

    /// Emit the items of an inline list-like construct: an array literal,
    /// a dict literal, a struct literal, call arguments or a tuple.
    ///
    /// Without comments the list keeps the canonical one-line layout. A
    /// comment between two items switches the list to the expanded
    /// layout: one item per line, the trailing comment of an item stays
    /// on the item's line, and a comment that sat on its own line keeps
    /// its own line (#587).
    fn emit_inline_list<F>(&mut self, items: &[Span], mut emit_item: F)
    where
        F: FnMut(&mut Ctx, usize),
    {
        if items.is_empty() {
            return;
        }
        let open_end = self
            .open_delim_end_before(items[0].start)
            .unwrap_or(items[0].start);
        let last_end = items[items.len() - 1].end;
        let close_start = self.close_delim_start_after(last_end).unwrap_or(last_end);

        // Classify the comments of every gap: `gaps[i]` holds the gap
        // before item `i` (the first one is the gap after the opening
        // delimiter), `gaps[items.len()]` the gap after the last item.
        let gaps = self.gap_comments(items, open_end, close_start);
        let trailing: Vec<Vec<ClassifiedTrivia>> = gaps.iter().map(|g| g.0.clone()).collect();
        let own_line: Vec<Vec<ClassifiedTrivia>> = gaps.iter().map(|g| g.1.clone()).collect();

        if trailing.iter().all(|v| v.is_empty()) && own_line.iter().all(|v| v.is_empty()) {
            // Canonical layout: the whole list on one line.
            for i in 0..items.len() {
                if i > 0 {
                    self.text(", ");
                }
                emit_item(&mut *self, i);
            }
            // trailing_comma = "Always" adds a trailing comma even on one line.
            if self.config.trailing_comma == TrailingComma::Always {
                self.text(",");
            }
            return;
        }

        // Expanded layout. A comment right after the opening delimiter
        // stays on the delimiter's line (`f( // c`).
        for c in &trailing[0] {
            self.emit_comment_trailing(c);
        }
        let source_had_trailing_comma = self.has_trailing_comma(last_end, close_start);
        // Effective trailing comma decision based on config policy.
        let effective_trailing_comma = match self.config.trailing_comma {
            TrailingComma::Never => false,
            TrailingComma::MultiLineOnly => source_had_trailing_comma,
            TrailingComma::Always => true,
        };
        let saved = std::mem::take(&mut self.out);
        for i in 0..items.len() {
            if own_line[i].is_empty() {
                self.out.push(Doc::hard_line());
                self.consecutive_nls = 1;
            }
            for c in &own_line[i] {
                self.emit_comment_own_line(c);
            }
            emit_item(&mut *self, i);
            if i + 1 < items.len() || effective_trailing_comma {
                self.text(",");
            }
            for c in &trailing[i + 1] {
                self.emit_comment_trailing(c);
            }
        }
        // Own-line comments between the last item and the closing
        // delimiter. The hard line that precedes the delimiter ends the
        // last comment's line, so no extra break is emitted here.
        for c in &own_line[items.len()] {
            self.out.push(Doc::hard_line());
            self.emit_comment_text(c);
        }
        let body = std::mem::replace(&mut self.out, saved);
        self.out.push(Doc::Indent {
            contents: Box::new(Doc::Concat(body)),
        });
        self.out.push(Doc::hard_line());
        self.consecutive_nls = 1;
    }

    /// Start of the label that introduces the value at `value_start`
    /// (`S{a: 1}` → the `a`; `f(x = 1)` → the `x`).
    ///
    /// Named items carry their label in the AST only as a name, so the
    /// label's source position is recovered from the token stream.
    fn label_start_before(&self, value_start: u32) -> u32 {
        let idx = token_index_at_or_after(self.toks, value_start);
        if idx == 0 {
            return value_start;
        }
        let prev = &self.toks[idx - 1];
        if prev.end > value_start {
            return value_start;
        }
        match prev.kind {
            TokenKind::Ident => prev.start,
            TokenKind::Colon | TokenKind::Assign => {
                if idx >= 2 {
                    let label = &self.toks[idx - 2];
                    if label.kind == TokenKind::Ident {
                        return label.start;
                    }
                }
                value_start
            }
            _ => value_start,
        }
    }

    /// Does the source between `expr_end` and `next_start` contain a `;`
    /// (ignoring comments)? Used for `semicolons = "Auto"` to preserve
    /// the source's choice of statement terminators.
    fn has_trailing_semicolon(&self, expr_end: u32, next_start: u32) -> bool {
        let s = expr_end as usize;
        // Include the byte at `next_start` position: a `;` may sit directly
        // after the value expression, at the same offset as `span.end`.
        let e = (next_start as usize + 1).min(self.source.len());
        if s >= self.source.len() || s >= e {
            return false;
        }
        let segment = &self.source[s..e];
        // Strip comments, then check for `;`.
        let mut stripped = String::new();
        let mut in_line_comment = false;
        let mut in_block_comment = false;
        let mut i = 0;
        let bytes = segment.as_bytes();
        while i < bytes.len() {
            if in_line_comment {
                if bytes[i] == b'\n' {
                    in_line_comment = false;
                }
                i += 1;
                continue;
            }
            if in_block_comment {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    in_block_comment = false;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
                continue;
            }
            stripped.push(bytes[i] as char);
            i += 1;
        }
        stripped.contains(';')
    }

    /// Does `span` cover any `|>` pipeline operator? Pipeline chains are
    /// desugared by the parser into nested `Call` nodes; re-emitting them
    /// structurally would lose the `|>` token, so the emitter renders
    /// their original source range verbatim.
    ///
    /// `pipe_starts` is built in source order (sorted), so containment is
    /// a binary search — O(log n) per call site instead of O(pipes).
    fn has_pipe_in(&self, span: Span) -> bool {
        let idx = self.pipe_starts.partition_point(|&p| p < span.start);
        self.pipe_starts.get(idx).is_some_and(|&p| p < span.end)
    }

    /// Does `span` cover a `!` macro bang? `sqlz!{...}` desugars to a
    /// `Call` node; re-emitting structurally would lose the `!`, so the
    /// emitter renders the original source range verbatim.
    ///
    /// Sorted offsets → binary search, matching [`Self::has_pipe_in`].
    fn has_bang_in(&self, span: Span) -> bool {
        let idx = self.bang_starts.partition_point(|&p| p < span.start);
        self.bang_starts.get(idx).is_some_and(|&p| p < span.end)
    }

    /// Emit a statement with AST-aware spacing. Stmt tokens include
    /// their full trivia; we walk the AST only to inject the right
    /// spaces at known boundaries (between type/expr in `Decl`,
    /// between target/value in `Assign`, etc.). For simplicity
    /// here we just emit tokens verbatim and rely on the verify
    /// check to reject any drift.
    fn emit_stmt(&mut self, stmt: &Stmt) {
        let span = stmt.span();
        // If `// fmt: skip` preceded this statement, emit it verbatim
        // instead of structurally reformatting.
        if self.skip_next {
            self.skip_next = false;
            self.emit_raw(span);
            return;
        }
        let mark = self.out.len();
        self.emit_stmt_inner(stmt);
        // Safety net: a comment inside the statement that the structural
        // emitter could not place would be dropped, and the post-format
        // verification would then reject the whole file ("comment
        // dropped"), leaving it unformattable (#587). Re-emit the
        // statement verbatim instead: the comment survives and the file
        // stays formattable.
        if self.has_unemitted_comment(span) {
            self.out.truncate(mark);
            self.mark_comments_emitted(span);
            self.emit_raw(span);
        }
    }

    fn emit_stmt_inner(&mut self, stmt: &Stmt) {
        let span = stmt.span();
        match stmt {
            Stmt::Decl {
                ty,
                name,
                value,
                pub_,
                is_const,
                is_state,
                ..
            } => {
                if *pub_ {
                    self.text("pub");
                    self.space();
                }
                if *is_state {
                    self.text("state");
                    self.space();
                }
                if *is_const {
                    self.text("const");
                    self.space();
                }
                self.text(name.name.clone());
                if let Some(t) = ty {
                    self.text(":");
                    self.emit_ty(t);
                    self.space();
                    self.text("=");
                    self.space();
                } else if *is_const {
                    self.space();
                    self.text("=");
                    self.space();
                } else {
                    self.space();
                    self.text(":=");
                    self.space();
                }
                self.emit_expr(value);
                // semicolons policy: Always adds ";", Auto preserves source.
                match self.config.semicolons {
                    SemiStyle::Always => self.text(";"),
                    SemiStyle::Auto => {
                        if self.has_trailing_semicolon(value.span().end, span.end) {
                            self.text(";");
                        }
                    }
                    SemiStyle::Never => {}
                }
            }
            Stmt::Assign { target, value, .. } => {
                self.emit_expr(target);
                self.space();
                self.text("=");
                self.space();
                self.emit_expr(value);
                // semicolons policy: Always adds ";", Auto preserves source.
                match self.config.semicolons {
                    SemiStyle::Always => self.text(";"),
                    SemiStyle::Auto => {
                        if self.has_trailing_semicolon(value.span().end, span.end) {
                            self.text(";");
                        }
                    }
                    SemiStyle::Never => {}
                }
            }
            Stmt::CompoundAssign {
                target, op, value, ..
            } => {
                self.emit_expr(target);
                self.space();
                self.text(format!("{}=", op.symbol()));
                self.space();
                self.emit_expr(value);
            }
            Stmt::Import {
                path,
                alias,
                items,
                pub_,
                ..
            } => {
                if *pub_ {
                    self.text("pub");
                    self.space();
                }
                self.text("import");
                self.space();
                for (i, p) in path.iter().enumerate() {
                    if i > 0 {
                        self.text(".");
                    }
                    self.text(p);
                }
                if let Some(a) = alias {
                    self.space();
                    self.text("as");
                    self.space();
                    self.text(a.clone());
                }
                if !items.is_empty() {
                    self.text("(");
                    for (i, item) in items.iter().enumerate() {
                        if i > 0 {
                            self.text(", ");
                        }
                        match item {
                            ImportItem::Wildcard { .. } => self.text("*"),
                            ImportItem::Named { name, alias, .. } => {
                                self.text(name.clone());
                                if let Some(a) = alias {
                                    self.space();
                                    self.text("as");
                                    self.space();
                                    self.text(a.clone());
                                }
                            }
                        }
                    }
                    self.text(")");
                }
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
                for dec in decorators {
                    self.text("@");
                    for (i, p) in dec.path.iter().enumerate() {
                        if i > 0 {
                            self.text(".");
                        }
                        self.text(p);
                    }
                    if !dec.args.is_empty() || !dec.named.is_empty() {
                        self.text("(");
                        let mut first = true;
                        for arg in &dec.args {
                            if !first {
                                self.text(", ");
                            }
                            first = false;
                            self.emit_expr(arg);
                        }
                        for (aname, arg) in &dec.named {
                            if !first {
                                self.text(", ");
                            }
                            first = false;
                            self.text(aname.name.clone());
                            self.text(": ");
                            self.emit_expr(arg);
                        }
                        self.text(")");
                    }
                    self.hard_line();
                }
                if stmt_is_pub(stmt) {
                    self.text("pub");
                    self.space();
                }
                self.text("func");
                self.space();
                for (i, p) in name.iter().enumerate() {
                    if i > 0 {
                        self.text(".");
                    }
                    self.text(p);
                }
                if !generics.is_empty() {
                    self.text("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.text(", ");
                        }
                        self.text(g.name.name.clone());
                        if !g.bounds.is_empty() {
                            self.text(": ");
                            for (j, b) in g.bounds.iter().enumerate() {
                                if j > 0 {
                                    self.text(" + ");
                                }
                                self.text(b.name());
                            }
                        }
                    }
                    self.text(">");
                }
                self.text("(");
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        self.text(", ");
                    }
                    self.text(&p.name.name);
                    if let Some(t) = &p.ty {
                        self.text(": ");
                        self.emit_ty(t);
                    }
                    if let Some(d) = &p.default {
                        self.space();
                        self.text("=");
                        self.space();
                        self.emit_expr(d);
                    }
                }
                self.text(")");
                if let Some(r) = ret {
                    self.space();
                    self.text("->");
                    self.space();
                    self.emit_ty(r);
                }
                self.space();
                self.text("{");
                self.emit_block_body(body.span.start, body.span.end, &body.stmts);
                self.text("}");
            }
            Stmt::Return { value, .. } => {
                self.text("return");
                if let Some(v) = value {
                    self.space();
                    self.emit_expr(v);
                }
            }
            Stmt::Struct {
                name,
                generics,
                fields,
                ..
            } => {
                if stmt_is_pub(stmt) {
                    self.text("pub");
                    self.space();
                }
                self.text("struct");
                self.space();
                for (i, n) in name.iter().enumerate() {
                    if i > 0 {
                        self.text(".");
                    }
                    self.text(n);
                }
                if !generics.is_empty() {
                    self.text("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.text(", ");
                        }
                        self.text(g.name.clone());
                    }
                    self.text(">");
                }
                self.space();
                if fields.is_empty() {
                    self.text("{}");
                } else {
                    // Canonical expanded form (4-space indent, trailing comma):
                    // struct Task {
                    //     id: int,
                    //     name: str,
                    // }
                    self.text("{");
                    let field_spans: Vec<Span> = fields
                        .iter()
                        .map(|(n, t)| Span::new(n.span.start, t.span.end))
                        .collect();
                    let open_end = self
                        .open_delim_end_before(field_spans[0].start)
                        .unwrap_or(field_spans[0].start);
                    let last_end = field_spans[field_spans.len() - 1].end;
                    let close_start = self.close_delim_start_after(last_end).unwrap_or(last_end);
                    let gaps = self.gap_comments(&field_spans, open_end, close_start);
                    let saved = std::mem::take(&mut self.out);
                    for (i, (n, t)) in fields.iter().enumerate() {
                        // A comment before the field keeps its own line.
                        let leading = &gaps[i].1;
                        if leading.is_empty() {
                            self.out.push(Doc::hard_line());
                            self.consecutive_nls = 1;
                        } else {
                            for c in leading {
                                self.out.push(Doc::hard_line());
                                self.emit_comment_text(c);
                            }
                            self.out.push(Doc::hard_line());
                            self.consecutive_nls = 1;
                        }
                        // Embedded (anonymous) fields print in short form.
                        let embedded = matches!(&t.kind, TyKind::Named(full, args)
                            if args.is_empty()
                                && full.rsplit('.').next().unwrap_or(full) == n.name);
                        if embedded {
                            self.text(n.name.clone());
                        } else {
                            self.text(n.name.clone());
                            self.text(": ");
                            self.emit_ty(t);
                        }
                        self.text(",");
                        // A comment after the field stays on the field's line.
                        for c in &gaps[i + 1].0 {
                            self.emit_comment_trailing(c);
                        }
                    }
                    // Comments before the closing brace keep their own line.
                    for c in &gaps[fields.len()].1 {
                        self.out.push(Doc::hard_line());
                        self.emit_comment_text(c);
                    }
                    let body = std::mem::replace(&mut self.out, saved);
                    self.out.push(Doc::Indent {
                        contents: Box::new(Doc::Concat(body)),
                    });
                    self.out.push(Doc::hard_line());
                    self.consecutive_nls = 1;
                    self.text("}");
                }
            }
            Stmt::TypeAlias {
                name,
                generics,
                target,
                ..
            } => {
                if stmt_is_pub(stmt) {
                    self.text("pub");
                    self.space();
                }
                self.text("type");
                self.space();
                for (i, n) in name.iter().enumerate() {
                    if i > 0 {
                        self.text(".");
                    }
                    self.text(n);
                }
                if !generics.is_empty() {
                    self.text("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.text(", ");
                        }
                        self.text(g.name.clone());
                    }
                    self.text(">");
                }
                self.space();
                self.text("=");
                self.space();
                self.emit_ty(target);
            }
            Stmt::Enum {
                name,
                generics,
                variants,
                variable,
                ..
            } => {
                if stmt_is_pub(stmt) {
                    self.text("pub");
                    self.space();
                }
                self.text("enum");
                self.space();
                for (i, n) in name.iter().enumerate() {
                    if i > 0 {
                        self.text(".");
                    }
                    self.text(n);
                }
                if !generics.is_empty() {
                    self.text("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.text(", ");
                        }
                        self.text(g.name.clone());
                    }
                    self.text(">");
                }
                if *variable {
                    self.text("..");
                }
                self.space();
                self.text("{");
                let variant_spans: Vec<Span> = variants
                    .iter()
                    .map(|(v, payload)| match payload {
                        Some(pty) => Span::new(v.span.start, pty.span.end),
                        None => v.span,
                    })
                    .collect();
                let open_end = self
                    .open_delim_end_before(variant_spans[0].start)
                    .unwrap_or(variant_spans[0].start);
                let last_end = variant_spans[variant_spans.len() - 1].end;
                let close_start = self.close_delim_start_after(last_end).unwrap_or(last_end);
                let gaps = self.gap_comments(&variant_spans, open_end, close_start);
                let saved = std::mem::take(&mut self.out);
                for (i, (vname, payload)) in variants.iter().enumerate() {
                    let leading = &gaps[i].1;
                    if leading.is_empty() {
                        self.out.push(Doc::hard_line());
                        self.consecutive_nls = 1;
                    } else {
                        for c in leading {
                            self.out.push(Doc::hard_line());
                            self.emit_comment_text(c);
                        }
                        self.out.push(Doc::hard_line());
                        self.consecutive_nls = 1;
                    }
                    self.text(vname.name.clone());
                    if let Some(pty) = payload {
                        self.text("(");
                        self.emit_ty(pty);
                        self.text(")");
                    }
                    self.text(",");
                    for c in &gaps[i + 1].0 {
                        self.emit_comment_trailing(c);
                    }
                }
                for c in &gaps[variants.len()].1 {
                    self.out.push(Doc::hard_line());
                    self.emit_comment_text(c);
                }
                let body = std::mem::replace(&mut self.out, saved);
                self.out.push(Doc::Indent {
                    contents: Box::new(Doc::Concat(body)),
                });
                self.out.push(Doc::hard_line());
                self.consecutive_nls = 1;
                self.text("}");
            }
            Stmt::Impl {
                name,
                generics,
                methods,
                trait_name,
                span,
                ..
            } => {
                if stmt_is_pub(stmt) {
                    self.text("pub");
                    self.space();
                }
                self.text("impl");
                self.space();
                // `impl Trait for Type` prints the trait before the `for`;
                // inherent impls print just the type.
                if let Some(t) = trait_name {
                    for (i, n) in t.iter().enumerate() {
                        if i > 0 {
                            self.text(".");
                        }
                        self.text(n);
                    }
                    self.text(" for ");
                }
                for (i, n) in name.iter().enumerate() {
                    if i > 0 {
                        self.text(".");
                    }
                    self.text(n);
                }
                if !generics.is_empty() {
                    self.text("<");
                    for (i, g) in generics.iter().enumerate() {
                        if i > 0 {
                            self.text(", ");
                        }
                        self.text(g.name.clone());
                    }
                    self.text(">");
                }
                self.space();
                self.text("{");
                let lbrace = self
                    .lbrace_index(span.start, span.end)
                    .map(|i| self.toks[i].start)
                    .unwrap_or(span.start);
                self.emit_block_body(lbrace, span.end, methods);
                self.text("}");
            }
            Stmt::Trait {
                name,
                methods,
                span,
                ..
            } => {
                if stmt_is_pub(stmt) {
                    self.text("pub");
                    self.space();
                }
                self.text("trait");
                self.space();
                for (i, n) in name.iter().enumerate() {
                    if i > 0 {
                        self.text(".");
                    }
                    self.text(n);
                }
                self.space();
                self.text("{");
                let lbrace = self
                    .lbrace_index(span.start, span.end)
                    .map(|i| self.toks[i].start)
                    .unwrap_or(span.start);
                self.emit_trait_body(lbrace, span.end, methods);
                self.text("}");
            }
            Stmt::For {
                vars, iter, body, ..
            } => {
                self.text("for");
                self.space();
                for (i, v) in vars.iter().enumerate() {
                    if i > 0 {
                        self.text(", ");
                    }
                    self.text(v.name.clone());
                }
                self.space();
                self.text("in");
                self.space();
                self.emit_expr(iter);
                self.space();
                self.text("{");
                self.emit_block_body(body.span.start, body.span.end, &body.stmts);
                self.text("}");
            }
            Stmt::Break { .. } => self.text("break"),
            Stmt::Continue { .. } => self.text("continue"),
            Stmt::Defer { expr, .. } => {
                self.text("defer");
                self.space();
                self.emit_expr(expr);
            }
            Stmt::Atomic { body, .. } => {
                self.text("atomic");
                self.space();
                self.emit_block_body(body.span.start, body.span.end, &body.stmts);
            }
            Stmt::Destructure { pat, value, .. } => {
                self.emit_pattern(pat);
                self.space();
                self.text(":=");
                self.space();
                self.emit_expr(value);
            }
            Stmt::ExternBlock { abi, items, .. } => {
                self.text("extern");
                self.space();
                self.text(format!("\"{abi}\""));
                self.space();
                self.text("{");
                for item in items {
                    self.text("func");
                    self.space();
                    self.text(item.name.name.clone());
                    self.text("(");
                    for (i, p) in item.params.iter().enumerate() {
                        if i > 0 {
                            self.text(", ");
                        }
                        self.text(p.name.name.clone());
                        if let Some(t) = &p.ty {
                            self.text(":");
                            self.emit_ty(t);
                        }
                    }
                    self.text(")");
                    if let Some(r) = &item.ret {
                        self.text(" -> ");
                        self.emit_ty(r);
                    }
                }
                self.text("}");
            }
            Stmt::Link { lib, .. } => {
                self.text("@link");
                self.text(format!("(\"{lib}\")"));
            }
            Stmt::Expr(e) => self.emit_expr(e),
        }
        // For statements that don't carry their own AST-aware
        // emission (only the simple ones above), fall back to
        // emitting the original span verbatim. This guarantees the
        // verify step sees an unchanged AST for those cases.
        let _ = span;
    }

    /// Emit a `{ ... }` body for byte range `[lbrace, rbrace_end)`.
    ///
    /// Statements are emitted into a scratch buffer wrapped in a single
    /// `Indent` so every line inside the braces is indented one level.
    /// Trivia gaps between statements (comments) are emitted from the
    /// original token stream; newlines are normalized by the structural
    /// `hard_line`s the emitter inserts, so spacing inside blocks is
    /// always standard regardless of the input. The trailing hard line
    /// (and thus the closing `}`) is emitted at the enclosing indent by
    /// the caller.
    fn emit_block_body(&mut self, lbrace: u32, rbrace_end: u32, stmts: &[Stmt]) {
        let brace_start = self
            .lbrace_index(lbrace, rbrace_end)
            .map(|i| self.toks[i].end)
            .unwrap_or(lbrace);
        let saved = std::mem::take(&mut self.out);
        let mut prev_end = brace_start;
        for s in stmts {
            let sp = s.span();
            // The line break comes first so any comment-only trivia in the
            // gap starts on its own line (comments attach to the newline
            // token that precedes the next statement).
            self.out.push(Doc::hard_line());
            self.consecutive_nls = 1;
            self.emit_gap_newlines(prev_end, sp.start);
            // Comments that attach directly to the statement's first token
            // (e.g. a header comment for the block's first statement) live
            // exactly at the gap boundary and were skipped above.
            self.emit_boundary_comments(sp.start);
            self.emit_stmt(s);
            prev_end = sp.end;
        }
        // Trivia before the closing `}`.
        if let Some(idx) = self.rbrace_index(prev_end, rbrace_end) {
            self.emit_gap_newlines(prev_end, self.toks[idx].start);
            for c in &self.toks[idx].leading {
                self.emit_trivia(c);
            }
        }
        let body = std::mem::replace(&mut self.out, saved);
        self.out.push(Doc::Indent {
            contents: Box::new(Doc::Concat(body)),
        });
        self.out.push(Doc::hard_line());
        self.consecutive_nls = 1;
    }

    /// Emit a `trait` body: each signature on its own line, comments in the
    /// gaps preserved exactly like [`Ctx::emit_block_body`]. Signatures are
    /// `TraitMethod` nodes rather than statements, so this mirrors the block
    /// emitter instead of reusing it.
    fn emit_trait_body(
        &mut self,
        lbrace: u32,
        rbrace_end: u32,
        methods: &[zz_frontend::ast::TraitMethod],
    ) {
        let brace_start = self
            .lbrace_index(lbrace, rbrace_end)
            .map(|i| self.toks[i].end)
            .unwrap_or(lbrace);
        let saved = std::mem::take(&mut self.out);
        let mut prev_end = brace_start;
        for m in methods {
            self.out.push(Doc::hard_line());
            self.consecutive_nls = 1;
            self.emit_gap_newlines(prev_end, m.span.start);
            self.emit_boundary_comments(m.span.start);
            self.emit_trait_method_sig(m);
            prev_end = m.span.end;
        }
        // Trivia before the closing `}`.
        if let Some(idx) = self.rbrace_index(prev_end, rbrace_end) {
            self.emit_gap_newlines(prev_end, self.toks[idx].start);
            for c in &self.toks[idx].leading {
                self.emit_trivia(c);
            }
        }
        let body = std::mem::replace(&mut self.out, saved);
        self.out.push(Doc::Indent {
            contents: Box::new(Doc::Concat(body)),
        });
        self.out.push(Doc::hard_line());
        self.consecutive_nls = 1;
    }

    /// `func name(self, a: T) -> R` — one signature inside a trait body.
    fn emit_trait_method_sig(&mut self, m: &zz_frontend::ast::TraitMethod) {
        self.text("func");
        self.space();
        self.text(m.name.clone());
        self.text("(");
        for (i, p) in m.params.iter().enumerate() {
            if i > 0 {
                self.text(", ");
            }
            self.text(p.name.name.clone());
            if let Some(t) = &p.ty {
                self.text(":");
                self.emit_ty(t);
            }
            if let Some(d) = &p.default {
                self.space();
                self.text("=");
                self.space();
                self.emit_expr(d);
            }
        }
        self.text(")");
        if let Some(r) = &m.ret {
            self.text(" -> ");
            self.emit_ty(r);
        }
    }

    /// Emit comment trivia attached to the token that starts exactly at
    /// `byte` (the first significant token of a statement). Such comments
    /// sit on the gap boundary and are invisible to range-walking.
    fn emit_boundary_comments(&mut self, byte: u32) {
        let idx = token_index_at_or_after(self.toks, byte);
        if idx >= self.toks.len() {
            return;
        }
        // Clone to avoid holding an immutable borrow across the mutable
        // `emit_trivia` call.
        let (start, leading) = {
            let t = &self.toks[idx];
            if t.start != byte {
                return;
            }
            (t.start, t.leading.clone())
        };
        let _ = start;
        for c in &leading {
            if c.is_comment() && self.emit_comment_once(c) {
                self.out.push(Doc::hard_line());
                self.consecutive_nls = 1;
            }
        }
    }

    /// Emit comments immediately attached above a hoisted `import`.
    ///
    /// Line comments preceding an `import` attach (in the lexer) to the
    /// intervening `StmtEnd` token, not to the `import` token itself, so
    /// `emit_boundary_comments` misses them. Walk backwards from the
    /// import, collecting comment trivia on `StmtEnd` / `import` tokens
    /// until hitting real code; emit the collected comments in source
    /// order. Stops at blank separation implicitly by hitting code —
    /// blank lines are just empty `StmtEnd`s which we skip over while
    /// still collecting (the comment stays attached to the import).
    fn emit_attached_import_comments(&mut self, import_start: u32) {
        let idx = token_index_at_or_after(self.toks, import_start);
        if idx >= self.toks.len() {
            return;
        }
        let mut collected: Vec<ClassifiedTrivia> = Vec::new();
        let mut j = idx.saturating_sub(1);
        let mut first = true;
        loop {
            let (kind, start, leading) = {
                let t = &self.toks[j];
                (t.kind, t.start, t.leading.clone())
            };
            if start >= import_start {
                if j == 0 {
                    break;
                }
                j -= 1;
                continue;
            }
            // Stop at real code: any significant token other than the
            // statement terminator means we've reached the preceding
            // statement/expression.
            if kind != TokenKind::StmtEnd {
                break;
            }
            for c in leading.iter().rev() {
                if c.is_comment() {
                    collected.push(c.clone());
                }
            }
            if j == 0 {
                break;
            }
            // Only walk back over contiguous StmtEnd chain; the first
            // non-StmtEnd (code) stops the search on the next iteration.
            // To avoid pulling distant file-header comments across code,
            // stop after crossing code — handled above — but allow
            // multiple StmtEnds (blank lines) between comment and import.
            j -= 1;
            if first {
                first = false;
                // Always inspect at least two tokens back (StmtEnd + maybe
                // code) to find the attached comment.
            }
            // Safety bound: don't walk more than a handful of tokens back;
            // attached comments are always within 2-3 tokens.
            if idx.saturating_sub(j) > 8 {
                break;
            }
        }
        collected.reverse();
        for c in &collected {
            if self.emit_comment_once(c) {
                self.out.push(Doc::hard_line());
                self.consecutive_nls = 1;
            }
        }
    }

    /// Emit comment trivia (block comments) that sits inline between two
    /// expression operands, e.g. `a /* why */ + b`. Such comments are
    /// leading trivia of the token that follows them.
    fn emit_inline_comments(&mut self, after: u32, before: u32) {
        if before <= after {
            return;
        }
        let idx = token_index_at_or_after(self.toks, after);
        let mut idx = idx;
        while idx < self.toks.len() {
            let t = &self.toks[idx];
            if t.start >= before {
                break;
            }
            for c in &t.leading {
                if c.is_comment() {
                    self.emit_trivia(c);
                    self.space();
                }
            }
            idx += 1;
        }
    }

    /// Find the `}` token strictly inside `[start, end)`.
    fn rbrace_index(&self, start: u32, end: u32) -> Option<usize> {
        let idx = token_index_at_or_after(self.toks, start);
        for (i, t) in self.toks[idx..].iter().enumerate() {
            if t.start >= end {
                return None;
            }
            if t.kind == TokenKind::RBrace {
                return Some(idx + i);
            }
        }
        None
    }

    /// Find the `{` token strictly inside `[start, end)`.
    fn lbrace_index(&self, start: u32, end: u32) -> Option<usize> {
        let idx = token_index_at_or_after(self.toks, start);
        for (i, t) in self.toks[idx..].iter().enumerate() {
            if t.start >= end {
                return None;
            }
            if t.kind == TokenKind::LBrace {
                return Some(idx + i);
            }
        }
        None
    }

    fn emit_pattern(&mut self, p: &Pattern) {
        match p {
            Pattern::Wildcard { .. } => self.text("_"),
            Pattern::Binding { name, .. } => self.text(name.name.clone()),
            Pattern::Literal { value, span, .. } => match value {
                // String patterns are raw-immutable (escapes preserved).
                Lit::Str(_) => self.emit_raw(*span),
                _ => self.emit_lit(value, *span),
            },
            Pattern::Variant { name, arg, .. } => {
                self.text(".");
                self.text(name.clone());
                if let Some(a) = arg {
                    self.text("(");
                    self.emit_pattern(a);
                    self.text(")");
                }
            }
            Pattern::Tuple { pats, span, .. } => {
                // Same form-preservation rule as the legacy formatter:
                // bare `a, b := ...` must not gain parens.
                let paren = self.source.as_bytes().get(span.start as usize) == Some(&b'(');
                if paren {
                    self.text("(");
                }
                for (i, p) in pats.iter().enumerate() {
                    if i > 0 {
                        self.text(", ");
                    }
                    self.emit_pattern(p);
                }
                if paren {
                    self.text(")");
                }
            }
            Pattern::Or { pats, .. } => {
                for (i, p) in pats.iter().enumerate() {
                    if i > 0 {
                        self.text(" | ");
                    }
                    self.emit_pattern(p);
                }
            }
        }
    }

    fn emit_ty(&mut self, t: &Ty) {
        match &t.kind {
            TyKind::Int => self.text("int"),
            TyKind::Float => self.text("float"),
            TyKind::Bool => self.text("bool"),
            TyKind::Str => self.text("str"),
            TyKind::Unit => self.text("unit"),
            TyKind::Void => self.text("void"),
            TyKind::Ptr { mutable, inner } => {
                self.text(if *mutable { "*mut " } else { "*const " });
                self.emit_ty(inner);
            }
            TyKind::Tuple(items) => {
                self.text("(");
                for (i, t) in items.iter().enumerate() {
                    if i > 0 {
                        self.text(", ");
                    }
                    self.emit_ty(t);
                }
                self.text(")");
            }
            TyKind::Option(inner) => {
                self.text("Option<");
                self.emit_ty(inner);
                self.text(">");
            }
            TyKind::Result(ok, err) => {
                self.text("Result<");
                self.emit_ty(ok);
                self.text(", ");
                self.emit_ty(err);
                self.text(">");
            }
            TyKind::Func(args, ret) => {
                self.text("func(");
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        self.text(", ");
                    }
                    self.emit_ty(a);
                }
                self.text(") -> ");
                self.emit_ty(ret);
            }
            TyKind::Array(inner) => {
                self.text("[");
                self.emit_ty(inner);
                self.text("]");
            }
            TyKind::Dict(k, v) => {
                self.text("{");
                self.emit_ty(k);
                self.text(": ");
                self.emit_ty(v);
                self.text("}");
            }
            TyKind::Union(items) => {
                for (i, t) in items.iter().enumerate() {
                    if i > 0 {
                        self.text(" | ");
                    }
                    self.emit_ty(t);
                }
            }
            TyKind::Named(name, args) => {
                self.text(name.clone());
                if !args.is_empty() {
                    self.text("<");
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            self.text(", ");
                        }
                        self.emit_ty(a);
                    }
                    self.text(">");
                }
            }
        }
    }

    fn emit_lit(&mut self, l: &Lit, lit_span: Span) {
        match l {
            Lit::Int(n) => self.text(n.to_string()),
            Lit::Float(f) => self.text(format_float(*f)),
            // Lossless: raw source slice (escapes, quotes preserved).
            Lit::Str(_) => self.emit_raw(lit_span),
            Lit::Bool(b) => self.text(b.to_string()),
        }
    }

    fn emit_expr(&mut self, e: &Expr) {
        match e {
            Expr::Int { value, .. } => self.text(value.to_string()),
            Expr::Float { value, .. } => self.text(format_float(*value)),
            // CRITICAL: strings are immutable raw tokens. Emit the exact
            // source slice (delimiters, escapes like `\x0a`, internal
            // newlines/whitespace in `"""` blocks) verbatim. Never
            // re-escape or convert `"` <-> `"""`.
            Expr::Str { span, .. } => {
                self.emit_raw(*span);
            }
            Expr::Bool { value, .. } => self.text(value.to_string()),
            Expr::Ident { name, .. } => self.text(name.clone()),
            Expr::Path { parts, .. } => {
                for (i, p) in parts.iter().enumerate() {
                    if i > 0 {
                        self.text(".");
                    }
                    self.text(p);
                }
            }
            // Interpolated strings are also raw-immutable as a whole: the
            // outer literal (text, escapes, `"""` layout) is verbatim.
            // Inner `{expr}` nodes keep their source spelling too since
            // the whole span is copied; this guarantees no mutation of
            // string contents and trivial idempotence.
            Expr::Fmt { span, .. } => {
                self.emit_raw(*span);
            }
            Expr::Paren { expr, .. } => {
                self.text("(");
                self.emit_expr(expr);
                self.text(")");
            }
            Expr::Tuple { items, .. } => {
                self.text("(");
                let spans: Vec<Span> = items.iter().map(|e| e.span()).collect();
                self.emit_inline_list(&spans, |ctx, i| ctx.emit_expr(&items[i]));
                self.text(")");
            }
            Expr::Unary { op, expr, .. } => {
                self.text(op.symbol());
                self.emit_expr(expr);
            }
            Expr::Is { expr, ty, .. } => {
                self.emit_expr(expr);
                self.text(" is ");
                self.emit_ty(ty);
            }
            Expr::Binary {
                op, left, right, ..
            } => {
                self.emit_expr(left);
                self.space();
                // Inline block comments that appear between operands (they
                // attach as leading trivia of the operator token).
                self.emit_inline_comments(left.span().end, right.span().start);
                self.text(op.symbol());
                self.space();
                self.emit_expr(right);
            }
            Expr::Call {
                callee,
                args,
                named,
                span,
                ..
            } => {
                // Pipeline chains (`a |> f(b)`) are desugared into nested
                // `Call`s by the parser; re-emit their original source text
                // since no AST shape can reproduce the `|>` token.
                // Same for `sqlz!{...}` macros (desugared to `db.query`).
                //
                // Lossless with standardized spacing: single-line chains get
                // exactly one space around each `|>` (`a|>f` -> `a |> f`);
                // multiline chains keep their verbatim layout (newlines are
                // significant style). Splitting only at real `|>` token
                // offsets (never inside strings) guarantees no mutation of
                // string contents.
                if self.has_pipe_in(*span) || self.has_bang_in(*span) {
                    let s = span.start as usize;
                    let e = (span.end as usize).min(self.source.len());
                    if e > s {
                        let raw = &self.source[s..e];
                        if self.has_bang_in(*span) || raw.contains('\n') {
                            self.out.push(Doc::Text(raw));
                        } else if let Some(normalized) =
                            normalize_single_line_pipes(raw, s, &self.pipe_starts)
                        {
                            self.out.push(Doc::text_owned(Cow::Owned(normalized)));
                            self.consecutive_nls = 0;
                        } else {
                            self.out.push(Doc::Text(raw));
                        }
                    }
                    return;
                }
                self.emit_expr(callee);
                self.text("(");
                // Positional and named arguments form one list: a comment
                // between them must not split the argument list.
                let n_pos = args.len();
                let spans: Vec<Span> = args
                    .iter()
                    .map(|a| a.span())
                    .chain(
                        named
                            .iter()
                            .map(|(n, v)| Span::new(n.span.start, v.span().end)),
                    )
                    .collect();
                self.emit_inline_list(&spans, |ctx, i| {
                    if i < n_pos {
                        ctx.emit_expr(&args[i]);
                    } else {
                        let (n, v) = &named[i - n_pos];
                        ctx.text(n.name.clone());
                        ctx.text(": ");
                        ctx.emit_expr(v);
                    }
                });
                self.text(")");
            }
            Expr::Closure {
                params,
                ret_ty,
                body,
                ..
            } => {
                self.text("|");
                for (i, p) in params.iter().enumerate() {
                    if i > 0 {
                        self.text(", ");
                    }
                    self.text(&p.name.name);
                    if let Some(t) = &p.ty {
                        self.text(": ");
                        self.emit_ty(t);
                    }
                }
                self.text("|");
                if let Some(r) = ret_ty {
                    self.space();
                    self.text("->");
                    self.space();
                    self.emit_ty(r);
                }
                self.space();
                self.emit_expr(body);
            }
            Expr::If {
                cond, then, els, ..
            } => {
                self.text("if");
                self.space();
                self.emit_expr(cond);
                self.space();
                self.text("{");
                self.emit_block_body(then.span.start, then.span.end, &then.stmts);
                self.text("}");
                if let Some(e) = els {
                    self.space();
                    self.text("else");
                    self.space();
                    self.emit_expr(e);
                }
            }
            Expr::While { cond, body, .. } => {
                self.text("while");
                self.space();
                self.emit_expr(cond);
                self.space();
                self.text("{");
                self.emit_block_body(body.span.start, body.span.end, &body.stmts);
                self.text("}");
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                self.text("match");
                self.space();
                self.emit_expr(scrutinee);
                self.space();
                self.text("{");
                let arm_spans: Vec<Span> = arms.iter().map(|a| a.span).collect();
                let gaps = if arm_spans.is_empty() {
                    Vec::new()
                } else {
                    let open_end = self
                        .open_delim_end_before(arm_spans[0].start)
                        .unwrap_or(arm_spans[0].start);
                    let last_end = arm_spans[arm_spans.len() - 1].end;
                    let close_start = self.close_delim_start_after(last_end).unwrap_or(last_end);
                    self.gap_comments(&arm_spans, open_end, close_start)
                };
                for (i, arm) in arms.iter().enumerate() {
                    let saved = std::mem::take(&mut self.out);
                    // A comment before the arm keeps its own line, inside
                    // the arm's indentation.
                    for c in &gaps[i].1 {
                        self.emit_comment_text(c);
                        self.out.push(Doc::hard_line());
                        self.consecutive_nls = 1;
                    }
                    self.emit_pattern(&arm.pat);
                    if let Some(g) = &arm.guard {
                        self.space();
                        self.text("if");
                        self.space();
                        self.emit_expr(g);
                    }
                    self.space();
                    self.text("=>");
                    self.space();
                    // A bare `return` arm parses into a single-statement
                    // Block (identical AST to the braced form, by parser
                    // design). Re-emit it bare when the source had no
                    // braces, so formatting stays idempotent — same
                    // source-sniffing trick as `try` below. The sniff
                    // reads only the body's first byte: braced blocks
                    // start at `{`; the bare form's span starts at the
                    // pattern, and no pattern form opens with `{`.
                    match &arm.body {
                        Expr::Block(b)
                            if b.stmts.len() == 1
                                && !self
                                    .source
                                    .get(b.span.start as usize..)
                                    .is_some_and(|s| s.starts_with('{')) =>
                        {
                            self.emit_stmt(&b.stmts[0])
                        }
                        body => self.emit_expr(body),
                    };
                    // A comment after the arm stays on the arm's line.
                    for c in &gaps[i + 1].0 {
                        self.emit_comment_trailing(c);
                    }
                    let scratch = std::mem::replace(&mut self.out, saved);
                    let arm_doc = Doc::Indent {
                        contents: Box::new(Doc::Concat(vec![
                            Doc::hard_line(),
                            Doc::Concat(scratch),
                        ])),
                    };
                    self.out.push(arm_doc);
                }
                // Comments before the closing brace keep their own line.
                for c in &gaps[arms.len()].1 {
                    self.emit_comment_text(c);
                    self.out.push(Doc::hard_line());
                    self.consecutive_nls = 1;
                }
                self.out.push(Doc::hard_line());
                self.consecutive_nls = 1;
                self.text("}");
            }
            Expr::IfLet {
                pat,
                value,
                then,
                els,
                ..
            } => {
                self.text("if");
                self.space();
                self.text("let");
                self.space();
                self.emit_pattern(pat);
                self.space();
                self.text("=");
                self.space();
                self.emit_expr(value);
                self.space();
                self.text("{");
                self.emit_block_body(then.span.start, then.span.end, &then.stmts);
                self.text("}");
                if let Some(e) = els {
                    self.space();
                    self.text("else");
                    self.space();
                    self.emit_expr(e);
                }
            }
            Expr::Try { expr, span, .. } => {
                // Preserve the source form: prefix `try <chain>` stays prefix
                // (keeps `try a.b() + c` unambiguous), postfix `expr?` stays
                // postfix. Both lower to the same node, so sniff the keyword.
                let is_prefix = self
                    .source
                    .get(span.start as usize..)
                    .is_some_and(|s| s.starts_with("try ") || s.starts_with("try("));
                if is_prefix {
                    self.text("try ");
                    self.emit_expr(expr);
                } else {
                    self.emit_expr(expr);
                    self.text("?");
                }
            }
            Expr::Block(b) => {
                self.text("{");
                self.emit_block_body(b.span.start, b.span.end, &b.stmts);
                self.text("}");
            }
            Expr::Variant { name, arg, .. } => {
                self.text(".");
                self.text(name.clone());
                if let Some(a) = arg {
                    self.text("(");
                    self.emit_expr(a);
                    self.text(")");
                }
            }
            Expr::Break { .. } => self.text("break"),
            Expr::Continue { .. } => self.text("continue"),
            Expr::Array { elems, .. } => {
                self.text("[");
                let spans: Vec<Span> = elems.iter().map(|e| e.span()).collect();
                self.emit_inline_list(&spans, |ctx, i| ctx.emit_expr(&elems[i]));
                self.text("]");
            }
            Expr::Dict { entries, .. } => {
                self.text("{");
                let spans: Vec<Span> = entries
                    .iter()
                    .map(|(k, v)| Span::new(k.span().start, v.span().end))
                    .collect();
                self.emit_inline_list(&spans, |ctx, i| {
                    let (k, v) = &entries[i];
                    ctx.emit_expr(k);
                    ctx.text(": ");
                    ctx.emit_expr(v);
                });
                self.text("}");
            }
            Expr::Field { obj, name, .. } => {
                self.emit_expr(obj);
                self.text(".");
                self.text(name.clone());
            }
            Expr::Range { start, end, .. } => {
                self.emit_expr(start);
                self.text("..");
                self.emit_expr(end);
            }
            Expr::StructInit { name, fields, .. } => {
                self.text(name.clone());
                self.text("{");
                // A named field's label is not part of the AST node, so
                // the item span starts at the label in the source.
                let spans: Vec<Span> = fields
                    .iter()
                    .map(|(_, v)| {
                        let label = self.label_start_before(v.span().start);
                        Span::new(label, v.span().end)
                    })
                    .collect();
                self.emit_inline_list(&spans, |ctx, i| {
                    let (n, v) = &fields[i];
                    // Embedded shorthand: `Base{...}` instead of
                    // `Base: Base{...}` when the value constructs the
                    // embedded type itself.
                    let shorthand = matches!(v, Expr::StructInit { name: inner, .. }
                        if inner.rsplit('.').next().unwrap_or(inner.as_str()) == n.as_str());
                    if !shorthand {
                        ctx.text(n);
                        ctx.text(": ");
                    }
                    ctx.emit_expr(v);
                });
                self.text("}");
            }
            Expr::Index { obj, index, .. } => {
                self.emit_expr(obj);
                self.text("[");
                self.emit_expr(index);
                self.text("]");
            }
            Expr::Slice {
                obj, start, end, ..
            } => {
                self.emit_expr(obj);
                self.text("[");
                if let Some(s) = start {
                    self.emit_expr(s);
                }
                self.text(":");
                if let Some(e) = end {
                    self.emit_expr(e);
                }
                self.text("]");
            }
            Expr::ListComp {
                body,
                var,
                iter,
                filter,
                ..
            } => {
                self.text("[");
                self.emit_expr(body);
                self.space();
                self.text("for");
                self.space();
                self.text(var.name.clone());
                self.space();
                self.text("in");
                self.space();
                self.emit_expr(iter);
                if let Some(f) = filter {
                    self.space();
                    self.text("if");
                    self.space();
                    self.emit_expr(f);
                }
                self.text("]");
            }
        }
    }

    /// Emit trivia (comments, blank lines) strictly between `[start, end)`.
    /// Top-level gaps never contain significant tokens — anything in the
    /// range is pure trivia, or belongs to an import statement that the
    /// hoisting pass emitted elsewhere — so token text is NOT copied.
    fn emit_gap(&mut self, start: u32, end: u32) {
        self.emit_gap_impl(start, end, true);
    }

    /// Emit trivia between `[start, end)` without statement-boundary
    /// newlines (those are supplied by the emitter's structural hard
    /// lines). Comments and blank-line trivia are preserved.
    fn emit_gap_newlines(&mut self, start: u32, end: u32) {
        self.emit_gap_impl(start, end, false);
    }

    fn emit_gap_impl(&mut self, start: u32, end: u32, with_newlines: bool) {
        if end <= start {
            return;
        }
        let idx_start = token_index_at_or_after(self.toks, start);
        let mut idx = idx_start;
        while idx < self.toks.len() {
            let t = &self.toks[idx];
            if t.start >= end {
                break;
            }
            for c in &t.leading {
                self.emit_trivia(c);
                // In no-newline mode the comment's terminating newline is
                // a skipped StmtEnd token; give the comment its own line.
                if !with_newlines && c.is_comment() {
                    self.out.push(Doc::hard_line());
                    self.consecutive_nls = 1;
                }
            }
            if t.is_newline && with_newlines {
                self.hard_line();
            }
            idx += 1;
        }
    }
}

/// Helper: extract `pub_` from a Func/Struct/Impl variant.
fn stmt_is_pub(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Func { pub_, .. }
        | Stmt::Struct { pub_, .. }
        | Stmt::TypeAlias { pub_, .. }
        | Stmt::Enum { pub_, .. }
        | Stmt::Impl { pub_, .. }
        | Stmt::Trait { pub_, .. }
        | Stmt::Import { pub_, .. } => *pub_,
        _ => false,
    }
}

/// True for standard-library imports (`import std.*`): these sort first,
/// before third-party / local packages (goimports/isort grouping).
fn is_std_import(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Import { path, .. } => path.first().is_some_and(|p| p == "std"),
        _ => false,
    }
}

/// Total sort key for an import: `(group, path, pub_, alias, items)`.
///
/// Group 0 = `std.*`, group 1 = external/local packages. Paths compare
/// as dotted strings; `pub import` sorts after plain `import` of the same
/// path so the order is fully deterministic. The caller uses a stable
/// sort, so imports that compare equal keep their source order.
fn import_sort_key(stmt: &Stmt) -> (bool, String, bool, String, String) {
    match stmt {
        Stmt::Import {
            path,
            alias,
            items,
            pub_,
            ..
        } => {
            let external = !path.first().is_some_and(|p| p == "std");
            let mut items_key = String::new();
            for item in items {
                match item {
                    ImportItem::Wildcard { .. } => items_key.push('*'),
                    ImportItem::Named { name, alias, .. } => {
                        items_key.push_str(name);
                        if let Some(a) = alias {
                            items_key.push_str(" as ");
                            items_key.push_str(a);
                        }
                        items_key.push(';');
                    }
                }
            }
            (
                external,
                path.join("."),
                *pub_,
                alias.clone().unwrap_or_default(),
                items_key,
            )
        }
        _ => (true, String::new(), false, String::new(), String::new()),
    }
}

/// Normalize single-line `|>` chains to exactly one space on each side.
///
/// `raw` is the source slice for a Call span starting at byte `base`;
/// `pipe_starts` holds absolute byte offsets of real `|>` tokens (never
/// inside strings). Splitting only at those offsets guarantees string
/// contents (which may contain the characters `|>`) are untouched.
/// Returns `None` when no pipe lies inside (caller falls back to verbatim).
fn normalize_single_line_pipes(raw: &str, base: usize, pipe_starts: &[u32]) -> Option<String> {
    // Binary-search the sorted offsets to the slice window [base, base+len];
    // only pipes inside the span are relevant. No full scan, no re-sort.
    let base_u = base as u32;
    let end_u = base_u.saturating_add(raw.len() as u32);
    let lo = pipe_starts.partition_point(|&p| p < base_u);
    let hi = pipe_starts.partition_point(|&p| p < end_u);
    let window = &pipe_starts[lo..hi];
    if window.is_empty() {
        return None;
    }
    let mut parts: Vec<String> = Vec::with_capacity(window.len() + 1);
    let mut prev = 0usize;
    for &p in window {
        let rel = (p - base_u) as usize;
        // `|>` is two bytes; guard against malformed offsets.
        if rel < prev || rel + 2 > raw.len() {
            return None;
        }
        parts.push(raw[prev..rel].trim().to_string());
        prev = rel + 2;
    }
    parts.push(raw[prev..].trim().to_string());
    Some(parts.join(" |> "))
}

/// Render an `f64` literal exactly as the lexer accepted it: integers
/// keep their floating-point suffix/representation (`1.0` stays `1.0`,
/// never degrades to `1`), and `NAN`/infinity round-trip too. The lexer
/// only accepts `digits[.digits]` (optionally `_`-separated), so a
/// canonical decimal representation is always lexable back verbatim.
fn format_float(value: f64) -> String {
    if value.is_nan() {
        return "NAN".to_string();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "inf".to_string()
        } else {
            "-inf".to_string()
        };
    }
    let s = value.to_string();
    if !s.contains(['.', 'e', 'E', 'N', 'n']) {
        return format!("{s}.0");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use zz_frontend::parse;

    #[test]
    fn lowers_minimal_program() {
        let src = "x := 1 + 2\n";
        let p = parse(src).program;
        let config = FmtConfig::default();
        let (doc, _) = lower_program(&p, src, &config);
        let s = crate::printer::render(&doc, 80, 4, Eol::Lf, false);
        let p2 = parse(&s).program;
        assert_eq!(p.stmts.len(), p2.stmts.len());
    }

    #[test]
    fn lowers_trait_impl_with_trait_name() {
        // `impl Trait for Type` must emit `for <Trait>` between `impl` and
        // the type name. Without it, verification fails because the AST
        // fingerprint loses the `for Trait` portion.
        let src = "impl Counter for Boxed<{\n    func inc(self,) -> int {\n        return self.n;\n    }\n}\n";
        let p = parse(src).program;
        let config = FmtConfig::default();
        let (doc, eol) = lower_program(&p, src, &config);
        let out = crate::printer::render(&doc, 80, 4, eol, config.use_tabs);
        let reparsed = parse(&out).program;
        assert_eq!(p.stmts.len(), reparsed.stmts.len());

        // The formatted output must contain `impl Counter for Boxed` — the
        // `for <Trait>` portion must be present between `impl` and the type.
        assert!(
            out.contains("impl Counter for Boxed"),
            "impl must include `for <Trait>`: {out}"
        );
    }

    /// Helper: format source with a given config and return output string.
    fn fmt_with_config(src: &str, config: &FmtConfig) -> String {
        let p = parse(src).program;
        let (doc, eol) = lower_program(&p, src, config);
        crate::printer::render(&doc, 80, 4, eol, config.use_tabs)
    }

    #[test]
    fn trailing_comma_always_adds_trailing_comma() {
        let src = "[1, 2, 3]\n";
        let cfg = FmtConfig {
            trailing_comma: TrailingComma::Always,
            ..FmtConfig::default()
        };
        let out = fmt_with_config(src, &cfg);
        assert!(
            out.contains("[1, 2, 3,]"),
            "trailing_comma=always should add trailing comma: {out}"
        );
    }

    #[test]
    fn trailing_comma_never_removes_trailing_comma() {
        let src = "[1, 2, 3,]\n";
        let cfg = FmtConfig {
            trailing_comma: TrailingComma::Never,
            ..FmtConfig::default()
        };
        let out = fmt_with_config(src, &cfg);
        assert!(
            !out.contains("[1, 2, 3,]"),
            "trailing_comma=never should remove trailing comma: {out}"
        );
        assert!(
            out.contains("[1, 2, 3]"),
            "trailing_comma=never should still format: {out}"
        );
    }

    #[test]
    fn semicolons_always_adds_semicolons() {
        let src = "x := 1\ny: int = 2\n";
        let cfg = FmtConfig {
            semicolons: SemiStyle::Always,
            ..FmtConfig::default()
        };
        let out = fmt_with_config(src, &cfg);
        assert!(
            out.contains("x := 1;"),
            "semicolons=always should add semicolon after decl: {out}"
        );
        // Typed decls keep their existing spacing (no space after `:`)
        assert!(
            out.contains("y:int = 2;"),
            "semicolons=always should add semicolon after typed decl: {out}"
        );
    }

    #[test]
    fn semicolons_never_removes_semicolons() {
        let src = "x := 1;\ny: int = 2;\n";
        let cfg = FmtConfig {
            semicolons: SemiStyle::Never,
            ..FmtConfig::default()
        };
        let out = fmt_with_config(src, &cfg);
        assert!(
            !out.contains("x := 1;"),
            "semicolons=never should remove semicolon: {out}"
        );
        assert!(
            !out.contains("y: int = 2;"),
            "semicolons=never should remove semicolon from typed decl: {out}"
        );
    }

    #[test]
    fn semicolons_auto_preserves_source() {
        // Source with semicolons keeps them.
        let src_with = "x := 1;\n";
        let cfg = FmtConfig::default(); // Auto is default
        let out_with = fmt_with_config(src_with, &cfg);
        assert!(
            out_with.contains("x := 1;"),
            "semicolons=auto should preserve source semicolon: {out_with}"
        );

        // Source without semicolons doesn't get them added.
        let src_without = "x := 1\n";
        let out_without = fmt_with_config(src_without, &cfg);
        assert!(
            !out_without.contains("x := 1;"),
            "semicolons=auto should not add semicolon: {out_without}"
        );
    }

    #[test]
    fn fmt_skip_skips_next_statement() {
        // `// fmt: skip` before a statement causes it to be emitted verbatim.
        let src = "// fmt: skip\nfunc add(a:int,b:int)->int{return a+b}\n";
        let cfg = FmtConfig::default();
        let out = fmt_with_config(src, &cfg);
        assert!(
            out.contains("func add(a:int,b:int)->int{return a+b}"),
            "skipped statement should be verbatim: {out}"
        );
    }

    #[test]
    fn fmt_skip_only_affects_next_statement() {
        // `// fmt: skip` should only skip the immediately following statement.
        let src = "// fmt: skip\nx:int=1\ny: int = 2\n";
        let cfg = FmtConfig::default();
        let out = fmt_with_config(src, &cfg);
        assert!(
            out.contains("x:int=1"),
            "skipped statement should be verbatim: {out}"
        );
        assert!(
            out.contains("y:int = 2"),
            "next statement should be formatted normally: {out}"
        );
    }

    #[test]
    fn fmt_skip_inside_function_body() {
        let src = "func main() -> int {\n    // fmt: skip\n    x:int=1\n    y: int = 2\n    return x + y\n}\n";
        let cfg = FmtConfig::default();
        let out = fmt_with_config(src, &cfg);
        assert!(
            out.contains("x:int=1"),
            "skipped decl inside function should be verbatim: {out}"
        );
        assert!(
            out.contains("y:int = 2"),
            "next decl inside function should be formatted: {out}"
        );
    }

    #[test]
    fn fmt_skip_block_comment_not_recognized() {
        // `/* fmt: skip */` is a block comment, not a line comment, so it
        // should NOT trigger skipping.
        let src = "/* fmt: skip */\nx:int=1\n";
        let cfg = FmtConfig::default();
        let out = fmt_with_config(src, &cfg);
        assert!(
            out.contains("x:int = 1"),
            "block comment fmt: skip should not skip: {out}"
        );
    }

    #[test]
    fn fmt_skip_doc_comment_not_recognized() {
        // `/// fmt: skip` is a doc comment, not a line comment, so it
        // should NOT trigger skipping.
        let src = "/// fmt: skip\nx:int=1\n";
        let cfg = FmtConfig::default();
        let out = fmt_with_config(src, &cfg);
        assert!(
            out.contains("x:int = 1"),
            "doc comment fmt: skip should not skip: {out}"
        );
    }
}
