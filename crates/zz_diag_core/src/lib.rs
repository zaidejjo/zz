//! Diagnostic data shared by the frontend and the checker.
//!
//! This crate holds only the transport types — no rendering, no file store,
//! no `codespan-reporting` dependency — so every pipeline crate can emit
//! diagnostics without depending on the frontend renderer.

pub use zz_span_ast::Span;

mod kind;
pub use kind::DiagKind;

mod level;
pub use level::{LevelSet, LintGroup, LintLevel};

/// Diagnostic severity level.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Severity {
    Error,
    Warning,
    Help,
}

/// Safety classification for auto-fix suggestions.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum FixSafety {
    /// Single unambiguous candidate — safe to auto-apply.
    Safe,
    /// Multiple candidates — requires user choice or --hard.
    Ambiguous,
}

/// A structured machine-readable suggestion for auto-fix / LSP integration.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FixIt {
    /// The exact byte span to replace in the source.
    pub span: Span,
    /// The replacement string (empty string = deletion).
    pub replacement: String,
    /// Human-readable explanation of the fix.
    pub message: String,
    /// Safety classification for tiered auto-fix.
    pub safety: FixSafety,
    /// All candidate replacements for ambiguous fixes (empty for safe fixes).
    pub alternatives: Vec<String>,
}

impl FixIt {
    /// Create a safe fix (single unambiguous candidate).
    pub fn safe(span: Span, replacement: impl Into<String>, message: impl Into<String>) -> Self {
        FixIt {
            span,
            replacement: replacement.into(),
            message: message.into(),
            safety: FixSafety::Safe,
            alternatives: Vec::new(),
        }
    }

    /// Create an ambiguous fix with multiple candidates.
    /// `replacement` is the best/first candidate; `alternatives` is all candidates
    /// (including the best one). The first alternative is pre-selected.
    pub fn ambiguous(
        span: Span,
        replacement: impl Into<String>,
        message: impl Into<String>,
        alternatives: Vec<String>,
    ) -> Self {
        FixIt {
            span,
            replacement: replacement.into(),
            message: message.into(),
            safety: FixSafety::Ambiguous,
            alternatives,
        }
    }
}

/// A secondary source label: a second span with its own message, rendered
/// above the primary span (e.g. "variable defined as immutable here").
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SecondaryLabel {
    pub span: Span,
    pub message: String,
}

/// A frontend diagnostic, decoupled from any file store.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RawDiag {
    pub severity: Severity,
    /// Stable error code (e.g. `Z0001`), or `None` for diagnostics that have
    /// not yet been assigned a code.
    pub code: Option<ErrorCode>,
    pub message: String,
    pub span: Option<Span>,
    pub notes: Vec<String>,
    pub fixits: Vec<FixIt>,
    /// Secondary source labels (rendered above the primary span).
    /// Multiple labels are supported for multi-span diagnostics
    /// (e.g. "expected `Box<str>` here" + "found `Box<int>` here").
    pub secondary: Vec<SecondaryLabel>,
}

// --- Stable error codes ----------------------------------------------------

/// A stable, machine-readable error code, e.g. `Z0001`.
///
/// Codes are assigned per diagnostic *kind*, not per occurrence, so the
/// same code always means the same thing. They appear in text and JSON
/// output and are looked up by `zz explain <code>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ErrorCode(pub u32);

impl ErrorCode {
    /// Create a new error code from a u32, rendered as `Z{:04}`.
    pub const fn new(n: u32) -> Self {
        Self(n)
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Z{:04}", self.0)
    }
}

impl serde::Serialize for ErrorCode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&format!("Z{:04}", self.0))
    }
}

impl<'de> serde::Deserialize<'de> for ErrorCode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        let s = s.strip_prefix('Z').unwrap_or(&s);
        let n: u32 = s
            .parse()
            .map_err(|e| serde::de::Error::custom(format!("invalid error code: {e}")))?;
        Ok(ErrorCode(n))
    }
}

/// One entry in the error-code catalog: the code, a human-readable title,
/// a description, and a before/after example pair.
#[derive(Debug, Clone)]
pub struct ErrorCatalogEntry {
    pub code: ErrorCode,
    pub title: &'static str,
    pub description: &'static str,
    /// Example of broken code that triggers this code.
    pub bad_example: &'static str,
    /// Example of corrected code.
    pub fixed_example: &'static str,
    /// The user's offending code pattern, shown by `zz explain` under
    /// "Your code pattern:". `None` means no pattern section (today's
    /// behavior). Must be valid ZZ syntax; short (≤3 lines).
    pub example_source: Option<&'static str>,
}

/// The catalog of all error codes, indexed by code number.
///
/// Every diagnostic that carries a code must have an entry here; the
/// `error_codes_have_explanations` test enforces this in both directions.
/// All error codes, sorted by number.
pub static ALL_ERROR_CODES: &[ErrorCatalogEntry] = &[
    ErrorCatalogEntry {
        code: ErrorCode(1),
        title: "undefined variable",
        description: "A name was used that has not been declared in scope.",
        bad_example: "println(foo)",
        fixed_example: "foo := 42\nprintln(foo)",
        example_source: Some("println(foo)"),
    },
    ErrorCatalogEntry {
        code: ErrorCode(2),
        title: "type mismatch",
        description: "An expression was used where a different type was expected.",
        bad_example: "x: str = \"hello\"",
        fixed_example: "x: int = 42",
        example_source: Some("x: str = 1"),
    },
    ErrorCatalogEntry {
        code: ErrorCode(3),
        title: "generic bound violation",
        description: "A type argument does not satisfy a trait bound (`Num`, `Ord`, ...).",
        bad_example: "func f<T: Num>(x: T) { ... }\nf(\"nope\")",
        fixed_example: "f(42)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(4),
        title: "non-exhaustive match",
        description: "A `match` does not cover every possible value of its scrutinee.",
        bad_example: "match opt { .some(v) => v }",
        fixed_example: "match opt { .some(v) => v, .none => 0 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(5),
        title: "unreachable match arm",
        description: "A match arm can never be reached because a previous arm covers it.",
        bad_example: "match x { _ => 1, .some(v) => v }",
        fixed_example: "match x { .some(v) => v, _ => 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(6),
        title: "missing return",
        description: "A non-`unit` function can fall through its body without returning.",
        bad_example: "func f() -> int { if c { 1 } }",
        fixed_example: "func f() -> int { if c { 1 } else { 0 } }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(7),
        title: "use before initialization",
        description: "A local variable may be read on some path before being assigned.",
        bad_example: "x: int\nif c { x = 1 }\nprintln(x)",
        fixed_example: "x: int = 0\nif c { x = 1 }\nprintln(x)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(8),
        title: "index out of bounds",
        description: "An array/tuple index is outside the valid range.",
        bad_example: "a: [int] = [1, 2]\nprintln(a[5])",
        fixed_example: "a: [int] = [1, 2]\nprintln(a[0])",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(9),
        title: "division by zero",
        description: "A division or remainder by a provably-zero divisor.",
        bad_example: "x: int = 1 / 0",
        fixed_example: "x: int = 1 / 2",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(10),
        title: "unknown field",
        description: "A struct field access uses a name that is not a field.",
        bad_example: "struct Point { x: int }\np: Point = Point { x: 1 }\nprintln(p.y)",
        fixed_example:
            "struct Point { x: int, y: int }\np: Point = Point { x: 1, y: 2 }\nprintln(p.y)",
        example_source: Some("struct Point { x: int }\np: Point = Point { x: 1 }\nprintln(p.y)"),
    },
    ErrorCatalogEntry {
        code: ErrorCode(11),
        title: "index operation on incompatible type",
        description: "An index or assignment-by-index is used on a type that does not support it (string, bytes, or non-indexable type).",
        bad_example: "s: str = \"hello\"\ns[0] = 'x'",
        fixed_example: "a: [int] = [1, 2]\na[0] = 3",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(12),
        title: "unknown struct",
        description: "A struct initialization or field access references a struct that has not been declared.",
        bad_example: "p: Nope = Nope { x: 1 }",
        fixed_example: "struct Point { x: int }\np: Point = Point { x: 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(13),
        title: "unknown variant",
        description: "A match arm or pattern references a variant that does not exist on the enum.",
        bad_example: "match opt { .nope(v) => v }",
        fixed_example: "match opt { .some(v) => v, .none => 0 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(14),
        title: "control flow outside of context",
        description: "`break`, `continue`, `return`, or `defer` is used outside the construct that allows it (loop, function, etc.).",
        bad_example: "func f() { break }",
        fixed_example: "func f() { loop { break } }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(15),
        title: "expected boolean",
        description: "A condition or context requires a `bool` but a different type was found.",
        bad_example: "if 1 { }",
        fixed_example: "if true { }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(16),
        title: "http.request has no field",
        description: "An `http.request` field access uses a name that is not a valid request field.",
        bad_example: "r: http.request = ...\nr.mothod",
        fixed_example: "r: http.request = ...\nr.method",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(17),
        title: "cannot assign to immutable variable",
        description: "An assignment targets a variable declared with `const` or `let`.",
        bad_example: "const x: int = 1\nx = 2",
        fixed_example: "var x: int = 1\nx = 2",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(18),
        title: "cannot assign to field of non-struct",
        description: "An assignment-by-field targets a value that is not a struct.",
        bad_example: "x: int = 5\nx.y = 3",
        fixed_example: "struct Point { y: int }\np: Point = Point { y: 0 }\np.y = 3",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(19),
        title: "unknown parameter or named argument",
        description: "A function call uses a named argument that does not match any parameter, or a named argument conflicts with a positional one.",
        bad_example: "func f(x: int) {}\nf(y: 1)",
        fixed_example: "func f(x: int) {}\nf(x: 1)",
        example_source: Some("func f(x: int) {}\nf(y: 1)"),
    },
    ErrorCatalogEntry {
        code: ErrorCode(20),
        title: "unknown function or method",
        description: "A function call references a function or method that has not been declared.",
        bad_example: "dont_exist()",
        fixed_example: "func exist() {}\nexist()",
        example_source: Some("dont_exist()"),
    },
    ErrorCatalogEntry {
        code: ErrorCode(21),
        title: "call arity error",
        description: "A function call provides the wrong number of arguments.",
        bad_example: "func f(x: int, y: int) {}\nf(1)",
        fixed_example: "func f(x: int, y: int) {}\nf(1, 2)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(22),
        title: "pattern argument error",
        description: "A `.ok`, `.err`, `.some`, or `.none` pattern is used with the wrong number of arguments.",
        bad_example: "match opt { .some => v }",
        fixed_example: "match opt { .some(v) => v }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(23),
        title: "link directive error",
        description: "An `@link` directive is missing its library name or is otherwise malformed.",
        bad_example: "@link",
        fixed_example: "@link(\"sqlite3\")",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(24),
        title: "question mark on non-Result type",
        description: "The `?` operator is used on a value that is not `Result` or `Option`.",
        bad_example: "x: int = 5\ny: int = x?",
        fixed_example: "r: Result<int, str] = Ok(42)\ny: int = r?",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(25),
        title: "duplicate definition",
        description: "A struct, type alias, function, or variable is defined more than once in the same scope.",
        bad_example: "func f() {}\nfunc f() {}",
        fixed_example: "func f() {}",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(26),
        title: "generic bound violation",
        description: "A generic parameter or type argument does not satisfy a required trait bound.",
        bad_example: "func f<T: Num>(x: T) {}\nf(\"nope\")",
        fixed_example: "func f<T: Num>(x: T) {}\nf(42)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(27),
        title: "enum or struct initialization error",
        description: "An enum variant or struct is initialized with incorrect arguments or fields.",
        bad_example: "struct Point { x: int }\np: Point = Point { y: 1 }",
        fixed_example: "struct Point { x: int }\np: Point = Point { x: 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(28),
        title: "type inference failed",
        description: "The type of a declaration cannot be inferred from its initializer.",
        bad_example: "x := []",
        fixed_example: "x: [int] = []",
        example_source: Some("x := []"),
    },
    ErrorCatalogEntry {
        code: ErrorCode(29),
        title: "deprecated trait bound",
        description: "A trait bound uses a deprecated trait that should no longer be used.",
        bad_example: "func f<T: DeprecatedTrait>(x: T) {}\nf(42)",
        fixed_example: "func f<T: NewTrait>(x: T) {}\nf(42)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(30),
        title: "no such member on namespace",
        description: "A member access on a namespace uses a name that is not a member of that namespace.",
        bad_example: "import std.fs\nfs.remve(\"x\")",
        fixed_example: "import std.fs\nfs.remove(\"x\")",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(31),
        title: "deprecated API usage",
        description: "A deprecated function or API is used; a successor API is available.",
        bad_example: "legacy_api()",
        fixed_example: "new_api()",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(32),
        title: "field access on non-struct value",
        description: "A field is read from a value whose type has no fields (e.g. an `int`, `str`, or primitive).",
        bad_example: "x: int = 5\nprintln(x.y)",
        fixed_example: "struct Point { y: int }\np: Point = Point { y: 3 }\nprintln(p.y)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(33),
        title: "cannot slice value of this type",
        description: "A slice expression is applied to a type that does not support slicing (only arrays, `str`, and `bytes` do).",
        bad_example: "x: int = 5\nprintln(x[0:1])",
        fixed_example: "a: [int] = [1, 2, 3]\nprintln(a[0:2])",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(34),
        title: "cannot iterate value of this type",
        description: "A `for` loop iterates a value that is not an array, range, or other iterable type.",
        bad_example: "x: int = 5\nfor v in x { println(v) }",
        fixed_example: "a: [int] = [1, 2, 3]\nfor v in a { println(v) }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(35),
        title: "cannot compare values of different types",
        description: "A comparison mixes incompatible types (e.g. `int` and `float`); cast one side explicitly.",
        bad_example: "if 1 < 2.0 { }",
        fixed_example: "if float(1).unwrap_or(0.0) < 2.0 { }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(36),
        title: "invalid operand for unary operator",
        description: "A unary operator (such as `-` or `~`) is applied to a type that does not support it.",
        bad_example: "x: str = \"a\"\ny := -x",
        fixed_example: "x: int = 1\ny := -x",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(37),
        title: "unused variable",
        description: "A local variable is declared but never read.",
        bad_example: "x := 42\nprintln(1)",
        fixed_example: "x := 42\nprintln(x)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(38),
        title: "unused import",
        description: "A module is imported but none of its names are referenced.",
        bad_example: "import std.math\nprintln(1)",
        fixed_example: "println(1)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(39),
        title: "unused function",
        description: "A function is declared but never called.",
        bad_example: "func unused() {}\nfunc used() {}\nused()",
        fixed_example: "func used() {}\nused()",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(40),
        title: "unreachable code",
        description: "A statement can never be reached because an earlier statement always exits.",
        bad_example: "func f() { return 1\nprintln(2) }",
        fixed_example: "func f() { return 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(41),
        title: "unused const",
        description: "A module-level const is declared but never read.",
        bad_example: "const MAX: int = 100\nprintln(1)",
        fixed_example: "const MAX: int = 100\nprintln(MAX)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(42),
        title: "unused struct field",
        description: "A struct field is declared but never read.",
        bad_example: "struct Point { x: int, y: int }\np: Point = Point { x: 1, y: 2 }\nprintln(p.x)",
        fixed_example: "struct Point { x: int }\np: Point = Point { x: 1 }\nprintln(p.x)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(43),
        title: "unused enum variant",
        description: "An enum variant is declared but never constructed or matched.",
        bad_example: "enum E { A, B }\nlet e: E = .A\nmatch e { .A => 1 }",
        fixed_example: "enum E { A }\nlet e: E = .A\nmatch e { .A => 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(44),
        title: "unused type alias",
        description: "A type alias is declared but never referenced in a type position.",
        bad_example: "type Id = int\nlet x: int = 1\nprintln(x)",
        fixed_example: "type Id = int\nlet x: Id = 1\nprintln(x)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(45),
        title: "module not found",
        description: "An import references a module that does not exist.",
        bad_example: "import std.nope\nprintln(1)",
        fixed_example: "import std.math\nprintln(math.sin(1))",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(46),
        title: "circular import",
        description: "Two modules import each other, creating a cycle that cannot be resolved.",
        bad_example: "import a\n// module b imports a, a imports b",
        fixed_example: "import a\n// break the cycle: move shared code into a third module",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(47),
        title: "trait bound not satisfied",
        description: "A type used where a trait bound is required does not implement that trait.",
        bad_example: "func f<T: Draw>(t: T) { t.draw() }\nf(42)",
        fixed_example: "func f<T: Draw>(t: T) { t.draw() }\nf(some_drawable)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(48),
        title: "ambiguous import",
        description: "An import binds a name that conflicts with another binding in scope.",
        bad_example: "import std.math\nimport std.str\nlet sin = 1\nprintln(sin)",
        fixed_example: "import std.math\nprintln(math.sin(1))",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(49),
        title: "lifetime or borrow error",
        description: "A reference outlives the value it borrows, or a borrow conflicts with a mutation.",
        bad_example: "let r = &tmp\nlet tmp = 1\nprintln(*r)",
        fixed_example: "let tmp = 1\nlet r = &tmp\nprintln(*r)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(50),
        title: "`state` used outside module level",
        description: "`state` declarations are only allowed at module level in v1.",
        bad_example: "func f() { state x := 1 }",
        fixed_example: "state x := 1\nfunc f() { x = 2 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(51),
        title: "`state` holds closure/function type",
        description: "A `state` may not hold a closure or function value, because closures capture by reference through shared heap cells.",
        bad_example: "state f := |x| x + 1",
        fixed_example: "state data := 1\nlet f = |x| x + data",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(52),
        title: "read of `state` before init",
        description: "A `state` was read before its initializer ran.",
        bad_example: "state x := 1\nfoo(x)",
        fixed_example: "state x := 1\nfoo(x)  // after init, guaranteed",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(53),
        title: "non-whitelisted native or user call in auto-atomic statement",
        description: "A statement touching a `state` may only use literals, operators, and whitelisted pure natives.",
        bad_example: "state n := 0\nn = foo()",
        fixed_example: "atomic { n = foo() }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(54),
        title: "blocking call inside `atomic { }`",
        description: "Blocking calls (chan.recv, task.join, sleep, …) are forbidden inside `atomic { }`.",
        bad_example: "atomic { ch.recv() }",
        fixed_example: "let v = ch.recv()\natomic { n = v }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(55),
        title: "check-then-act on `state`",
        description: "A `state` was read in one statement and written in a different reachable statement outside `atomic { }`.",
        bad_example: "if n > 0 { n = n - 1 }",
        fixed_example: "atomic { if n > 0 { n = n - 1 } }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(56),
        title: "plain global reachable from a task",
        description: "A mutable global accessed from a `task.spawn` closure must be declared `state`.",
        bad_example: "n := 0\ntask.spawn(|_| { n = 1 })",
        fixed_example: "state n := 0\ntask.spawn(|_| { n = 1 })",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(57),
        title: "yield/block while atomic depth > 0",
        description: "A task yielded or blocked while holding the state lock.",
        bad_example: "atomic { time.sleep(time.millis(10)) }",
        fixed_example: "let _ = time.sleep(time.millis(10))\natomic { n = 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(58),
        title: "state reads in one statement separated by a call",
        description: "One statement reads two different `state` bindings in separate pure regions (separated by a call), so it can observe two different snapshots.",
        bad_example: "state a := 0\nstate b := 0\nx := pick(a, f(), b)",
        fixed_example: "atomic { x := pick(a, f(), b) }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(59),
        title: "shadow declaration",
        description: "A declaration shadows an outer binding of the same name; the outer binding keeps its value.",
        bad_example: "x := 1\nif c { x := 2 }\nprintln(x)",
        fixed_example: "x := 1\nif c { x = 2 }\nprintln(x)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(60),
        title: "cannot call a non-callable value",
        description: "A value that is not a function is used in a call position.",
        bad_example: "x: int = 5\nx()",
        fixed_example: "func f() {}\nf()",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(61),
        title: "discarded non-unit value",
        description: "An expression statement yields a non-`unit` value that is silently discarded.",
        bad_example: "func f() -> int { 1 }\nf()",
        fixed_example: "func f() -> int { 1 }\n_ := f()",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(62),
        title: "match guard not native-evaluable",
        description: "A `match` guard uses an expression native (AOT) builds cannot evaluate.",
        bad_example: "match x { _ if foo() => 1 }",
        fixed_example: "match x { _ => { let v = foo(); if v { 1 } else { 0 } } }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(63),
        title: "pattern does not match scrutinee type",
        description: "A match arm's pattern is incompatible with the type being matched.",
        bad_example: "match x { .ok(v) => v }  // x is an Option, not a Result",
        fixed_example: "match x { .some(v) => v, .none => 0 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(64),
        title: "cannot print a function value",
        description: "A bare function value is passed to `print`/`println` instead of calling it.",
        bad_example: "println(fn)",
        fixed_example: "println(fn())",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(65),
        title: "cannot use `?` / `try` here",
        description: "The `?` operator is used outside a function returning `Result`/`Option`, or on a non-`Result`/`Option` value.",
        bad_example: "func f() { let x = Ok(1)? }",
        fixed_example: "func f() -> Result<int, str> { let x = Ok(1)?; x }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(66),
        title: "method takes no arguments",
        description: "A method is called but its signature takes no arguments.",
        bad_example: "x.method()",
        fixed_example: "x.method",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(67),
        title: "enum variant holds a value",
        description: "A payload-carrying enum variant is used as a bare value instead of being constructed with its argument.",
        bad_example: "Token.IntLit",
        fixed_example: "Token.IntLit(42)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(68),
        title: "enum variant argument count",
        description: "An enum variant is constructed with the wrong number of arguments.",
        bad_example: "Point { x: 1, y: 2, z: 3 }",
        fixed_example: "Point { x: 1, y: 2 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(69),
        title: "nested function not supported",
        description: "A function is declared inside another function; use a closure instead.",
        bad_example: "func outer() { func inner() {} }",
        fixed_example: "func outer() { let inner = |x| x; }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(70),
        title: "unknown method",
        description: "A method call targets a name that is not a method of the receiver's type.",
        bad_example: "let s: str = \"hi\"\ns.lenth()",
        fixed_example: "let s: str = \"hi\"\ns.length()",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(71),
        title: "inference hint from usage context",
        description: "A declaration's type could not be inferred, but how the variable is used suggests a concrete type.",
        bad_example: "n := []\nn = n + 1",
        fixed_example: "n: int = []\nn = n + 1",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(72),
        title: "primitive cast suggestion",
        description: "A type mismatch between primitives can be fixed with an explicit cast.",
        bad_example: "x: int = \"5\"",
        fixed_example: "x: int = int(\"5\")",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(73),
        title: "missing import",
        description: "A name is used that is exported by an unimported stdlib module.",
        bad_example: "println(sin(1))",
        fixed_example: "import std.math\nprintln(sin(1))",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(74),
        title: "method shadowing free function",
        description: "A method call on a typed receiver resolves to a free function instead of a receiver method.",
        bad_example: "let s: str = \"hi\"\ns.to_upper()",
        fixed_example: "let s: str = \"hi\"\nstr.upper(s)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(75),
        title: "ambiguous trait method",
        description: "A method name is provided by multiple trait bounds, so the call is ambiguous.",
        bad_example: "func f<T: A + B>(t: T) { t.draw() }\nf(x)",
        fixed_example: "func f<T: A>(t: T) { t.draw() }\nf(x)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(76),
        title: "discarded non-unit function tail",
        description: "A function without a `->` return type ends in a non-`unit` expression that is silently discarded.",
        bad_example: "func f() { if cond { 1 } }\nfn main() { f() }",
        fixed_example: "func f() -> int { if cond { 1 } else { 0 } }\nfn main() { f() }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(77),
        title: "deferred generic bound not satisfied",
        description: "A generic parameter's trait bound could not be checked at the call site because the argument type was still unresolved; after all bodies are checked, the bound still does not hold.",
        bad_example: "func need<T: Draw>(x: T) -> str { return x.draw() }\nfunc main() { xs := []\n    println(need(xs[0]))\n    xs = [42] }",
        fixed_example: "func need<T: Draw>(x: T) -> str { return x.draw() }\nfunc main() { xs := []\n    println(need(xs[0]))\n    xs = [Circle { r: 1 }]\n    impl Draw for Circle { func draw(self) -> str { return \"circle\" } } }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(78),
        title: "heterogeneous literal element types",
        description: "An array or dict literal mixes element types (e.g. `int` and `str`); make all elements the same type or annotate the container and convert the outlier.",
        bad_example: "v := [1, \"a\"]",
        fixed_example: "v: [int] = [1, 2]\n// or\nv: [int | str] = [1, \"a\"]",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(79),
        title: "unused struct",
        description: "A struct type is declared but never instantiated.",
        bad_example: "struct Point { x: int, y: int }\nprintln(1)",
        fixed_example: "struct Point { x: int, y: int }\nlet p = Point { x: 1, y: 2 }\nprintln(p.x)",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(80),
        title: "unknown lint group",
        description: "@lint names a lint group that does not exist.",
        bad_example: "@lint(allow = bogus)\nfunc main() -> int { 1 }",
        fixed_example: "@lint(allow = unused)\nfunc main() -> int { 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(81),
        title: "invalid lint level",
        description: "@lint gives a value that is not a valid level for the named action.",
        bad_example: "@lint(allow = bogus)\nfunc main() -> int { 1 }",
        fixed_example: "@lint(allow = unused)\nfunc main() -> int { 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(82),
        title: "duplicate lint key",
        description: "@lint repeats the same action key within one decorator.",
        bad_example: "@lint(allow = unused, allow = match)\nfunc main() -> int { 1 }",
        fixed_example: "@lint(allow = unused)\n@lint(deny = match)\nfunc main() -> int { 1 }",
        example_source: None,
    },
    ErrorCatalogEntry {
        code: ErrorCode(83),
        title: "dead lint suppression",
        description: "@lint suppresses a group that emits no warning in this scope.",
        bad_example: "@lint(allow = variant)\nfunc main() -> int { 1 }",
        fixed_example: "@lint(allow = unused)\nfunc main() -> int { 1 }",
        example_source: None,
    },
];

/// Look up a catalog entry by code. Returns `None` for unknown codes.
pub fn error_code_lookup(code: ErrorCode) -> Option<&'static ErrorCatalogEntry> {
    ALL_ERROR_CODES.iter().find(|e| e.code == code)
}

/// Stable diagnostic category for a code, used as the `kind` field in
/// machine-readable (JSON) output so editors and CI can dedupe and group
/// diagnostics independently of the code number.
pub fn error_code_kind(code: ErrorCode) -> Option<&'static str> {
    Some(match code {
        ErrorCode(1) => "undefined_variable",
        ErrorCode(2) => "type_mismatch",
        ErrorCode(3) => "generic_bound_violation",
        ErrorCode(4) => "non_exhaustive_match",
        ErrorCode(5) => "unreachable_match_arm",
        ErrorCode(6) => "missing_return",
        ErrorCode(7) => "use_before_initialization",
        ErrorCode(8) => "index_out_of_bounds",
        ErrorCode(9) => "division_by_zero",
        ErrorCode(10) => "unknown_field",
        ErrorCode(11) => "index_on_incompatible_type",
        ErrorCode(12) => "unknown_struct",
        ErrorCode(13) => "unknown_variant",
        ErrorCode(14) => "control_flow_outside_context",
        ErrorCode(15) => "expected_boolean",
        ErrorCode(16) => "http_request_no_field",
        ErrorCode(17) => "cannot_assign_to_immutable",
        ErrorCode(18) => "cannot_assign_to_field_of_non_struct",
        ErrorCode(19) => "unknown_parameter_or_named_argument",
        ErrorCode(20) => "unknown_function_or_method",
        ErrorCode(21) => "call_arity_error",
        ErrorCode(22) => "pattern_argument_error",
        ErrorCode(23) => "link_directive_error",
        ErrorCode(24) => "question_mark_on_non_result",
        ErrorCode(25) => "duplicate_definition",
        ErrorCode(26) => "generic_bound_violation",
        ErrorCode(27) => "enum_or_struct_initialization_error",
        ErrorCode(28) => "type_inference_failed",
        ErrorCode(29) => "deprecated_trait_bound",
        ErrorCode(30) => "no_such_member_on_namespace",
        ErrorCode(31) => "deprecated_api_usage",
        ErrorCode(32) => "field_access_on_non_struct",
        ErrorCode(33) => "cannot_slice_value",
        ErrorCode(34) => "cannot_iterate_value",
        ErrorCode(35) => "cannot_compare_different_types",
        ErrorCode(36) => "invalid_operand_for_unary_operator",
        ErrorCode(37) => "unused_variable",
        ErrorCode(38) => "unused_import",
        ErrorCode(39) => "unused_function",
        ErrorCode(40) => "unreachable_code",
        ErrorCode(41) => "unused_const",
        ErrorCode(42) => "unused_struct_field",
        ErrorCode(43) => "unused_enum_variant",
        ErrorCode(44) => "unused_type_alias",
        ErrorCode(45) => "module_not_found",
        ErrorCode(46) => "circular_import",
        ErrorCode(47) => "trait_bound_not_satisfied",
        ErrorCode(48) => "ambiguous_import",
        ErrorCode(49) => "lifetime_or_borrow_error",
        ErrorCode(50) => "state_used_outside_module_level",
        ErrorCode(51) => "state_holds_closure_function_type",
        ErrorCode(52) => "read_of_state_before_init",
        ErrorCode(53) => "non_whitelisted_native_in_auto_atomic",
        ErrorCode(54) => "blocking_call_inside_atomic",
        ErrorCode(55) => "check_then_act_on_state",
        ErrorCode(56) => "plain_global_reachable_from_task",
        ErrorCode(57) => "yield_block_while_atomic_depth",
        ErrorCode(58) => "state_reads_separated_by_call",
        ErrorCode(59) => "shadow_declaration",
        ErrorCode(60) => "cannot_call_a_non_callable_value",
        ErrorCode(61) => "discarded_non_unit_value",
        ErrorCode(62) => "match_guard_not_native_evaluable",
        ErrorCode(63) => "pattern_does_not_match_scrutinee_type",
        ErrorCode(64) => "cannot_print_a_function_value",
        ErrorCode(65) => "cannot_use_question_mark_here",
        ErrorCode(66) => "method_takes_no_arguments",
        ErrorCode(67) => "enum_variant_holds_a_value",
        ErrorCode(68) => "enum_variant_argument_count",
        ErrorCode(69) => "nested_function_not_supported",
        ErrorCode(70) => "unknown_method",
        ErrorCode(71) => "inference_hint_from_usage_context",
        ErrorCode(72) => "primitive_cast_suggestion",
        ErrorCode(73) => "missing_import",
        ErrorCode(74) => "method_shadowing_free_function",
        ErrorCode(75) => "ambiguous_trait_method",
        ErrorCode(76) => "discarded_non_unit_function_tail",
        ErrorCode(77) => "deferred_generic_bound_not_satisfied",
        ErrorCode(78) => "heterogeneous_literal_element_types",
        ErrorCode(79) => "unused_struct",
        ErrorCode(80) => "unknown_lint_group",
        ErrorCode(81) => "invalid_lint_level",
        ErrorCode(82) => "duplicate_lint_key",
        ErrorCode(83) => "dead_lint_suppression",
        _ => return None,
    })
}

/// Render `Z{:04}` for display.
pub fn error_code_display(code: ErrorCode) -> String {
    format!("Z{:04}", code.0)
}

// --- constructors ----------------------------------------------------------

pub fn error(message: impl Into<String>) -> RawDiag {
    RawDiag {
        severity: Severity::Error,
        code: None,
        message: message.into(),
        span: None,
        notes: Vec::new(),
        fixits: Vec::new(),
        secondary: Vec::new(),
    }
}

pub fn error_at(message: impl Into<String>, span: Span) -> RawDiag {
    RawDiag {
        severity: Severity::Error,
        code: None,
        message: message.into(),
        span: Some(span),
        notes: Vec::new(),
        fixits: Vec::new(),
        secondary: Vec::new(),
    }
}

pub fn warning(message: impl Into<String>) -> RawDiag {
    RawDiag {
        severity: Severity::Warning,
        code: None,
        message: message.into(),
        span: None,
        notes: Vec::new(),
        fixits: Vec::new(),
        secondary: Vec::new(),
    }
}

pub fn warning_at(message: impl Into<String>, span: Span) -> RawDiag {
    RawDiag {
        severity: Severity::Warning,
        code: None,
        message: message.into(),
        span: Some(span),
        notes: Vec::new(),
        fixits: Vec::new(),
        secondary: Vec::new(),
    }
}

pub fn note(message: impl Into<String>) -> RawDiag {
    RawDiag {
        severity: Severity::Help,
        code: None,
        message: message.into(),
        span: None,
        notes: Vec::new(),
        fixits: Vec::new(),
        secondary: Vec::new(),
    }
}

impl RawDiag {
    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    pub fn with_fixit(mut self, fixit: FixIt) -> Self {
        self.fixits.push(fixit);
        self
    }

    /// Attach a secondary source label (rendered above the primary span).
    pub fn with_secondary(mut self, label: SecondaryLabel) -> Self {
        self.secondary.push(label);
        self
    }

    pub fn with_severity(mut self, severity: Severity) -> Self {
        self.severity = severity;
        self
    }
    pub fn with_code(mut self, code: ErrorCode) -> Self {
        debug_assert!(
            error_code_lookup(code).is_some(),
            "error code {code} is not in ALL_ERROR_CODES"
        );
        self.code = Some(code);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_codes_are_unique_and_sorted() {
        let mut prev = 0u32;
        for entry in ALL_ERROR_CODES {
            assert!(
                entry.code.0 > prev,
                "error codes must be unique and ascending: {} follows {}",
                entry.code,
                prev
            );
            prev = entry.code.0;
        }
    }

    #[test]
    fn every_catalog_entry_has_examples() {
        for entry in ALL_ERROR_CODES {
            assert!(
                !entry.title.is_empty(),
                "code {} has empty title",
                entry.code
            );
            assert!(
                !entry.description.is_empty(),
                "code {} has empty description",
                entry.code
            );
            assert!(
                !entry.bad_example.is_empty(),
                "code {} has empty bad_example",
                entry.code
            );
            assert!(
                !entry.fixed_example.is_empty(),
                "code {} has empty fixed_example",
                entry.code
            );
            assert_ne!(
                entry.bad_example, entry.fixed_example,
                "code {} examples are identical",
                entry.code
            );
        }
    }

    #[test]
    fn lookup_round_trips() {
        for entry in ALL_ERROR_CODES {
            let found = error_code_lookup(entry.code).expect("catalog lookup");
            assert_eq!(found.title, entry.title);
        }
    }

    #[test]
    fn z0080_to_z0083_have_catalog_entries() {
        for (code, title) in [
            (80, "unknown lint group"),
            (81, "invalid lint level"),
            (82, "duplicate lint key"),
            (83, "dead lint suppression"),
        ] {
            let entry = error_code_lookup(ErrorCode(code)).expect("catalog entry");
            assert_eq!(entry.code, ErrorCode(code), "code {code} title");
            assert_eq!(entry.title, title, "title for code {code}");
        }
    }
}
