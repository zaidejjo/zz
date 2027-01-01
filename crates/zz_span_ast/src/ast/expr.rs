//! Expression AST nodes.

use crate::ast::id::NodeId;
use crate::ast::types::Ty;
use crate::span::Span;

/// One piece of an interpolated string.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum FmtPart {
    /// Literal text (escapes already processed).
    Text(String),
    /// An embedded expression, rendered via its Display form.
    /// Optional format spec: `{val:.2f}`, `{val:x}`, etc.
    Expr(Box<Expr>, Option<String>),
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MatchArm {
    pub pat: Pattern,
    pub guard: Option<Expr>,
    pub body: Expr,
    pub span: Span,
    pub node_id: NodeId,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Pattern {
    Wildcard {
        span: Span,
        node_id: NodeId,
    },
    Binding {
        name: Ident,
        node_id: NodeId,
    },
    Literal {
        value: Lit,
        span: Span,
        node_id: NodeId,
    },
    Variant {
        name: String,
        arg: Option<Box<Pattern>>,
        span: Span,
        node_id: NodeId,
    },
    Tuple {
        pats: Vec<Pattern>,
        span: Span,
        node_id: NodeId,
    },
    Or {
        pats: Vec<Pattern>,
        span: Span,
        node_id: NodeId,
    },
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Lit {
    Int(i64),
    Float(f64),
    Str(String),
    Bool(bool),
}

/// An identifier with its source span.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Ident {
    pub name: String,
    pub span: Span,
}

/// Expression AST.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Expr {
    Int {
        value: i64,
        span: Span,
        node_id: NodeId,
    },
    Float {
        value: f64,
        span: Span,
        node_id: NodeId,
    },
    Str {
        value: String,
        span: Span,
        node_id: NodeId,
    },
    Bool {
        value: bool,
        span: Span,
        node_id: NodeId,
    },
    Ident {
        name: String,
        span: Span,
        node_id: NodeId,
    },
    /// Dotted path: `std.str.length`. Resolved as a single qualified name.
    Path {
        parts: Vec<String>,
        span: Span,
        node_id: NodeId,
    },
    /// Interpolated string: `"Hello {name}"`. Parts alternate between
    /// literal text and embedded expressions.
    Fmt {
        parts: Vec<FmtPart>,
        span: Span,
        node_id: NodeId,
    },
    /// Parenthesized expression. Kept in the AST so the printer preserves the
    /// parens (round-trip fidelity); the checker/interpreter just unwrap it.
    Paren {
        expr: Box<Expr>,
        span: Span,
        node_id: NodeId,
    },
    /// Tuple literal: `(a, b, c)`.
    Tuple {
        items: Vec<Expr>,
        span: Span,
        node_id: NodeId,
    },
    Unary {
        op: UnOp,
        expr: Box<Expr>,
        span: Span,
        node_id: NodeId,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
        span: Span,
        node_id: NodeId,
    },
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
        named: Vec<(Ident, Expr)>,
        span: Span,
        node_id: NodeId,
    },
    Closure {
        params: Vec<Param>,
        ret_ty: Option<Ty>,
        body: Box<Expr>,
        span: Span,
        node_id: NodeId,
    },
    If {
        cond: Box<Expr>,
        then: Block,
        els: Option<Box<Expr>>,
        span: Span,
        node_id: NodeId,
    },
    While {
        cond: Box<Expr>,
        body: Block,
        span: Span,
        node_id: NodeId,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
        span: Span,
        node_id: NodeId,
    },
    IfLet {
        pat: Pattern,
        value: Box<Expr>,
        then: Block,
        els: Option<Box<Expr>>,
        span: Span,
        node_id: NodeId,
    },
    /// Type test: `expr is T`. Evaluates to `bool`; when used as an `if`
    /// condition it narrows `expr` (when it is a variable) to `T` in the
    /// then-branch (flow-sensitive type narrowing).
    Is {
        expr: Box<Expr>,
        ty: Box<Ty>,
        span: Span,
        node_id: NodeId,
    },
    /// `?` postfix or prefix `try <postfix-chain>`: unwrap Option/Result or propagate.
    /// `try a.b().c()` = whole chain; `try a.b() + c` = only `a.b()`.
    Try {
        expr: Box<Expr>,
        span: Span,
        node_id: NodeId,
    },
    Block(Block),
    /// Variant constructor: `.ok(x)`, `.err(e)`, `.some(x)`, `.none`.
    Variant {
        name: String,
        arg: Option<Box<Expr>>,
        span: Span,
        node_id: NodeId,
    },
    /// Array literal: `[10, 20, 30]`.
    Array {
        elems: Vec<Expr>,
        span: Span,
        node_id: NodeId,
    },
    /// Dictionary literal: `{"name": "Zaid", "age": 20}`. Entries are
    /// `(key, value)` pairs.
    Dict {
        entries: Vec<(Expr, Expr)>,
        span: Span,
        node_id: NodeId,
    },
    /// Field access on a non-trivial base: `makePoint().x`. Pure identifier
    /// chains (`p.x`) parse as [`Expr::Path`] instead.
    Field {
        obj: Box<Expr>,
        name: String,
        span: Span,
        node_id: NodeId,
    },
    /// `a..b` — an integer range (used by `for` loops).
    Range {
        start: Box<Expr>,
        end: Box<Expr>,
        span: Span,
        node_id: NodeId,
    },
    /// `Point{ x: 1, y: 2 }` — struct construction with named fields.
    StructInit {
        name: String,
        fields: Vec<(String, Expr)>,
        span: Span,
        node_id: NodeId,
    },
    /// `arr[0]`, `dict["key"]`, `str[0]` — element access.
    Index {
        obj: Box<Expr>,
        index: Box<Expr>,
        span: Span,
        node_id: NodeId,
    },
    /// `s[1:3]`, `s[:2]`, `s[1:]` — array/string slicing.
    Slice {
        obj: Box<Expr>,
        start: Option<Box<Expr>>,
        end: Option<Box<Expr>>,
        span: Span,
        node_id: NodeId,
    },
    /// List comprehension: `[expr for x in iter]` or
    /// `[expr for x in iter if cond]`.
    ListComp {
        body: Box<Expr>,
        var: Ident,
        iter: Box<Expr>,
        filter: Option<Box<Expr>>,
        span: Span,
        node_id: NodeId,
    },
    /// `break` used as an expression (e.g. as a match arm body).
    /// Semantically identical to the `break` statement.
    Break {
        span: Span,
        node_id: NodeId,
    },
    /// `continue` used as an expression (e.g. as a match arm body).
    Continue {
        span: Span,
        node_id: NodeId,
    },
}

impl Expr {
    /// The stable parse-time identifier for this expression node.
    pub fn node_id(&self) -> NodeId {
        match self {
            Expr::Int { node_id, .. }
            | Expr::Float { node_id, .. }
            | Expr::Str { node_id, .. }
            | Expr::Bool { node_id, .. }
            | Expr::Ident { node_id, .. }
            | Expr::Path { node_id, .. }
            | Expr::Fmt { node_id, .. }
            | Expr::Paren { node_id, .. }
            | Expr::Tuple { node_id, .. }
            | Expr::Unary { node_id, .. }
            | Expr::Binary { node_id, .. }
            | Expr::Call { node_id, .. }
            | Expr::Closure { node_id, .. }
            | Expr::If { node_id, .. }
            | Expr::While { node_id, .. }
            | Expr::Match { node_id, .. }
            | Expr::IfLet { node_id, .. }
            | Expr::Is { node_id, .. }
            | Expr::Try { node_id, .. }
            | Expr::Variant { node_id, .. }
            | Expr::Array { node_id, .. }
            | Expr::Dict { node_id, .. }
            | Expr::Field { node_id, .. }
            | Expr::Range { node_id, .. }
            | Expr::StructInit { node_id, .. }
            | Expr::Index { node_id, .. }
            | Expr::Slice { node_id, .. }
            | Expr::ListComp { node_id, .. }
            | Expr::Break { node_id, .. }
            | Expr::Continue { node_id, .. } => *node_id,
            Expr::Block(b) => b.node_id,
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Expr::Int { span, .. }
            | Expr::Float { span, .. }
            | Expr::Str { span, .. }
            | Expr::Bool { span, .. }
            | Expr::Ident { span, .. }
            | Expr::Path { span, .. }
            | Expr::Fmt { span, .. }
            | Expr::Paren { span, .. }
            | Expr::Unary { span, .. }
            | Expr::Binary { span, .. }
            | Expr::Call { span, .. }
            | Expr::Closure { span, .. }
            | Expr::If { span, .. }
            | Expr::While { span, .. }
            | Expr::Match { span, .. }
            | Expr::IfLet { span, .. }
            | Expr::Is { span, .. }
            | Expr::Try { span, .. }
            | Expr::Variant { span, .. }
            | Expr::Array { span, .. }
            | Expr::Dict { span, .. }
            | Expr::Field { span, .. }
            | Expr::Range { span, .. }
            | Expr::StructInit { span, .. }
            | Expr::Index { span, .. }
            | Expr::Slice { span, .. }
            | Expr::ListComp { span, .. }
            | Expr::Break { span, .. }
            | Expr::Continue { span, .. }
            | Expr::Tuple { span, .. } => *span,
            Expr::Block(b) => b.span,
        }
    }
}

impl Pattern {
    /// The stable parse-time identifier for this pattern node.
    pub fn node_id(&self) -> NodeId {
        match self {
            Pattern::Wildcard { node_id, .. }
            | Pattern::Binding { node_id, .. }
            | Pattern::Literal { node_id, .. }
            | Pattern::Variant { node_id, .. }
            | Pattern::Tuple { node_id, .. }
            | Pattern::Or { node_id, .. } => *node_id,
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Pattern::Wildcard { span, .. } => *span,
            Pattern::Binding { name, .. } => name.span,
            Pattern::Literal { span, .. } => *span,
            Pattern::Variant { span, .. } => *span,
            Pattern::Tuple { span, .. } => *span,
            Pattern::Or { span, .. } => *span,
        }
    }
}

// Re-export from stmt.rs to avoid circular dependency
use crate::ast::stmt::{Block, Param};

use crate::ast::types::{BinOp, UnOp};
