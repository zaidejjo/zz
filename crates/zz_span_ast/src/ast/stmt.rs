//! Statement AST nodes.

use crate::ast::expr::{Expr, Ident, Pattern};
use crate::ast::id::NodeId;
use crate::ast::types::{BinOp, Ty};
use crate::span::Span;

/// A parameter in a function signature or closure.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Param {
    pub name: Ident,
    pub ty: Option<Ty>,
    pub default: Option<Box<Expr>>,
    pub span: Span,
}

/// A trait/type bound applicable to a generic parameter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TraitBound {
    Num,
    Ord,
    Eq,
    Display,
    /// A user-declared trait named in a bound (`<T: Draw>`). The parser
    /// accepts any identifier — single-file parsing cannot see the trait
    /// table — and the checker validates the name (with a suggestion)
    /// against its registered traits.
    User(String, Span),
    /// A deprecated trait bound: `TraitBound::User` with a deprecation message.
    /// Used when a trait is deprecated and should no longer be used.
    Deprecated(String, Span, Option<String>),
}

impl TraitBound {
    pub fn name(&self) -> &str {
        match self {
            TraitBound::Num => "Num",
            TraitBound::Ord => "Ord",
            TraitBound::Eq => "Eq",
            TraitBound::Display => "Display",
            TraitBound::User(n, _) => n,
            TraitBound::Deprecated(n, _, _) => n,
        }
    }

    /// True for the four built-in operator bounds (`Num`, `Ord`, `Eq`,
    /// `Display`); false for a user-declared trait.
    pub fn is_builtin(&self) -> bool {
        !matches!(
            self,
            TraitBound::User(_, _) | TraitBound::Deprecated(_, _, _)
        )
    }
}

/// One signature-only method in a `trait` declaration.
///
/// `params[0]` is always the `self` receiver (the parser rejects a
/// signature without it). Bodies live in `impl Trait for Type` blocks.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TraitMethod {
    pub name: String,
    pub params: Vec<Param>,
    pub ret: Option<Ty>,
    pub span: Span,
}

/// A generic parameter declaration with its trait bounds:
/// `T` in `func id<T>` or `T: Num + Ord` in `func min<T: Num + Ord>`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TypeParam {
    pub name: Ident,
    pub bounds: Vec<TraitBound>,
    pub span: Span,
}

/// A `{ ... }` block. Its value is the last expression statement, or unit.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub span: Span,
    pub node_id: NodeId,
}

/// Top-level program.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Program {
    pub stmts: Vec<Stmt>,
    /// Covers the entire source buffer, so printing a program reproduces the
    /// input exactly.
    pub span: Span,
}

/// A single item in a selective import list: `PI`, `PI as pi`, or `*`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ImportItem {
    /// Wildcard: `import module(*)`
    Wildcard { span: Span },
    /// Named import: `name` or `name as alias`
    Named {
        name: String,
        alias: Option<String>,
        span: Span,
    },
}

/// An explicit, compile-time decorator on a function definition.
///
/// `@name` applies `name` directly; `@name(args)` first calls `name(args)`
/// as a factory and applies the result. Application order is bottom-up
/// (closest to `func` applies first), matching Python semantics without any
/// runtime reflection: the desugar pass rewrites the decorated function
/// into an `__inner` function plus a wrapper with the original name.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Decorator {
    /// Dotted decorator path, e.g. `["auth", "login_required"]`.
    pub path: Vec<String>,
    /// Positional factory arguments (`@route("/path")`).
    pub args: Vec<Expr>,
    /// Named factory arguments (names carry spans for diagnostics).
    pub named: Vec<(Ident, Expr)>,
    pub span: Span,
}

/// A single function signature inside `extern "C" { ... }`.
/// No body — the implementation lives in C and is linked natively.
///
/// `name` is the ZZ-visible name, optionally dotted for namespaced plugins
/// (e.g. `zimg.resize`). `c_symbol` is the underlying C symbol; `None`
/// means "derive from the ZZ name by replacing `.` with `_`"
/// (`zimg.resize` → `zimg_resize`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExternFunc {
    pub name: Ident,
    pub params: Vec<Param>,
    pub ret: Option<Ty>,
    pub c_symbol: Option<String>,
    pub span: Span,
}

/// Statement AST.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Stmt {
    /// A variable declaration. `ty == None` is the short form (`x := 10`);
    /// `ty == Some(t)` is the explicit form (`x: int = 10`). `is_const`
    /// marks `const x = 10` / `const x: int = 10` — immutable bindings that
    /// cannot be reassigned.
    Decl {
        ty: Option<Ty>,
        name: Ident,
        value: Expr,
        span: Span,
        pub_: bool,
        is_const: bool,
        is_state: bool,
        node_id: NodeId,
    },
    /// `import std.str` — a dotted path of identifiers, optionally aliased
    /// (`import std.str as s`), with optional selective items
    /// (`import std.math(PI, sin)`).
    Import {
        path: Vec<String>,
        alias: Option<String>,
        /// Empty = full module import. Non-empty = selective/wildcard import.
        items: Vec<ImportItem>,
        span: Span,
        pub_: bool,
        node_id: NodeId,
    },
    Func {
        name: Vec<String>,
        generics: Vec<TypeParam>,
        params: Vec<Param>,
        ret: Option<Ty>,
        body: Block,
        span: Span,
        pub_: bool,
        /// Explicit decorators (`@name` / `@name(args)`) awaiting the
        /// compile-time desugar pass. Always empty after expansion.
        decorators: Vec<Decorator>,
        node_id: NodeId,
    },
    Return {
        value: Option<Expr>,
        span: Span,
        node_id: NodeId,
    },
    /// `struct Point { x: int, y: int }` — a named record type.
    /// For cross-module: `struct shapes.Point { ... }` stores ["shapes", "Point"].
    /// `generics` holds plain type parameters (`struct Box<T> { v: T }`);
    /// bounds are rejected by the parser (storage needs no constraints).
    Struct {
        name: Vec<String>,
        generics: Vec<Ident>,
        fields: Vec<(Ident, Ty)>,
        span: Span,
        pub_: bool,
        /// Explicit decorators (`@name` / `@name(args)`) awaiting the
        /// compile-time desugar pass. Always empty after expansion.
        decorators: Vec<Decorator>,
        node_id: NodeId,
    },
    /// `trait Draw { func draw(self) }` — a static-dispatch trait
    /// declaration. Methods are signatures only (no bodies, no generics);
    /// implementations live in `impl Draw for Type` blocks. Traits are
    /// checked and then erased: a bounded generic calls through the
    /// trait, and the engines dispatch on the receiver's concrete type.
    Trait {
        name: Vec<String>,
        methods: Vec<TraitMethod>,
        span: Span,
        pub_: bool,
        /// Optional `#[deprecated]` span — when set, using this trait as
        /// a bound emits a deprecation warning.
        deprecated: Option<Span>,
        /// Explicit decorators (`@name` / `@name(args)`) awaiting the
        /// compile-time desugar pass. Always empty after expansion.
        decorators: Vec<Decorator>,
        node_id: NodeId,
    },
    /// `impl Point { func dist(self) -> int { ... } }` — method block.
    /// Methods inside are registered as `TypeName.method_name` functions.
    /// `impl Box<T>` scopes `T` over every method (prepended to each
    /// method's own generics at registration, so call-site instantiation
    /// unifies struct arguments from the receiver automatically).
    ///
    /// `impl Trait for Type { ... }` sets `trait_name` to the trait's path
    /// and `name` to the implementing type; methods are registered exactly
    /// like inherent ones (so `value.method()` works unchanged) and the
    /// pair is recorded in the trait-impl table for bound checking.
    Impl {
        name: Vec<String>,
        generics: Vec<Ident>,
        methods: Vec<Stmt>,
        span: Span,
        pub_: bool,
        /// `Some(trait_path)` for `impl Trait for Type`, `None` for an
        /// inherent `impl Type`.
        trait_name: Option<Vec<String>>,
        node_id: NodeId,
    },
    /// `type Tokens = [Token]` — a named type alias. Generic aliases
    /// take plain parameters (`type Pair<T> = (T, T)`); use sites name
    /// their arguments (`Pair<int>`), exactly like generic structs.
    /// Aliases erase at check time (uses resolve to the target type),
    /// so the runtime, VM, and native codegen never see them.
    TypeAlias {
        name: Vec<String>,
        generics: Vec<Ident>,
        target: Ty,
        span: Span,
        pub_: bool,
        /// Explicit decorators (`@name` / `@name(args)`) awaiting the
        /// compile-time desugar pass. Always empty after expansion.
        decorators: Vec<Decorator>,
        node_id: NodeId,
    },
    /// `enum Token { IntLit(int), Eof }` — a user-defined tagged union.
    /// Each variant holds an optional single payload type (any type,
    /// including tuples for multi-value payloads). Generic enums take
    /// plain parameters (`enum Box<T> { V(T) }`); use sites name their
    /// arguments (`Box<int>`), exactly like generic structs. Values are
    /// constructed qualified (`Token.IntLit(1)`), matched by short name
    /// (`.IntLit(v)`), and erase to qualified `Object` values
    /// (`Token.IntLit`) so all engines share struct machinery.
    ///
    /// `variable` is true for the opt-in variable-mode form
    /// `enum Name.. { ... }`: values are laid out as tag + the active
    /// variant's payload only (no heap object, no padding to the largest
    /// variant). Fixed mode (`enum Name { ... }`, `variable == false`) is
    /// the default and keeps the boxed `ObjectValue` representation.
    Enum {
        name: Vec<String>,
        generics: Vec<Ident>,
        variants: Vec<(Ident, Option<Ty>)>,
        span: Span,
        pub_: bool,
        variable: bool,
        /// Explicit decorators (`@name` / `@name(args)`) awaiting the
        /// compile-time desugar pass. Always empty after expansion.
        decorators: Vec<Decorator>,
        node_id: NodeId,
    },
    /// `for x in xs { ... }` or `for k, v in dict { ... }` — iterate an
    /// array, range, or dictionary.
    For {
        vars: Vec<Ident>,
        iter: Box<Expr>,
        body: Block,
        span: Span,
        node_id: NodeId,
    },
    Break {
        span: Span,
        node_id: NodeId,
    },
    Continue {
        span: Span,
        node_id: NodeId,
    },
    /// `defer expr` — schedule expr to run when the enclosing scope exits.
    Defer {
        expr: Box<Expr>,
        span: Span,
        node_id: NodeId,
    },
    /// `atomic { ... }` — execute the body while holding the shared state
    /// lock. Contextual keyword: `atomic` at statement start followed by `{`.
    /// v1: a statement, not an expression; nested `atomic` is reentrant.
    Atomic {
        body: Block,
        span: Span,
        node_id: NodeId,
    },
    /// `target = value` — assignment to a variable or struct field.
    Assign {
        target: Expr,
        value: Expr,
        span: Span,
        node_id: NodeId,
    },
    /// `target OP= value` (`x += 1`, `arr[i] *= 2`) — compound
    /// assignment. Semantically `target = target OP value` with the
    /// receiver evaluated exactly once; never an alias or reference.
    CompoundAssign {
        target: Expr,
        op: BinOp,
        value: Expr,
        span: Span,
        node_id: NodeId,
    },
    /// Tuple destructuring: `(a, b) := expr`
    Destructure {
        pat: Pattern,
        value: Expr,
        span: Span,
        node_id: NodeId,
    },
    /// `extern "C" { func strlen(s: *const u8) -> int ... }` — raw C signatures.
    ExternBlock {
        abi: String,
        items: Vec<ExternFunc>,
        span: Span,
        node_id: NodeId,
    },
    /// `@link("sqlite3")` — request `-lsqlite3` at native link time.
    Link {
        lib: String,
        span: Span,
        node_id: NodeId,
    },
    Expr(Expr),
}

impl Stmt {
    /// The stable parse-time identifier for this statement node.
    pub fn node_id(&self) -> NodeId {
        match self {
            Stmt::Decl { node_id, .. }
            | Stmt::Func { node_id, .. }
            | Stmt::Return { node_id, .. }
            | Stmt::Import { node_id, .. }
            | Stmt::Struct { node_id, .. }
            | Stmt::TypeAlias { node_id, .. }
            | Stmt::Enum { node_id, .. }
            | Stmt::For { node_id, .. }
            | Stmt::Break { node_id, .. }
            | Stmt::Continue { node_id, .. }
            | Stmt::Defer { node_id, .. }
            | Stmt::Assign { node_id, .. }
            | Stmt::CompoundAssign { node_id, .. }
            | Stmt::ExternBlock { node_id, .. }
            | Stmt::Link { node_id, .. }
            | Stmt::Impl { node_id, .. }
            | Stmt::Trait { node_id, .. }
            | Stmt::Atomic { node_id, .. }
            | Stmt::Destructure { node_id, .. } => *node_id,
            Stmt::Expr(e) => e.node_id(),
        }
    }

    pub fn span(&self) -> Span {
        match self {
            Stmt::Decl { span, .. }
            | Stmt::Func { span, .. }
            | Stmt::Return { span, .. }
            | Stmt::Import { span, .. }
            | Stmt::Struct { span, .. }
            | Stmt::TypeAlias { span, .. }
            | Stmt::Enum { span, .. }
            | Stmt::For { span, .. }
            | Stmt::Break { span, .. }
            | Stmt::Continue { span, .. }
            | Stmt::Defer { span, .. }
            | Stmt::Assign { span, .. }
            | Stmt::Atomic { span, .. } => *span,
            Stmt::CompoundAssign { span, .. } => *span,
            Stmt::ExternBlock { span, .. } | Stmt::Link { span, .. } => *span,
            Stmt::Impl { span, .. } => *span,
            Stmt::Trait { span, .. } => *span,
            Stmt::Destructure { span, .. } => *span,
            Stmt::Expr(e) => e.span(),
        }
    }

    /// Returns the function name parts, or `None` if not a `Func`.
    pub fn func_name(&self) -> Option<&[String]> {
        match self {
            Stmt::Func { name, .. } => Some(name),
            _ => None,
        }
    }

    /// Returns the decorators on a `Func` node, or `None` if not a `Func`.
    pub fn func_decorators(&self) -> Option<&[Decorator]> {
        match self {
            Stmt::Func { decorators, .. } => Some(decorators),
            _ => None,
        }
    }
}
