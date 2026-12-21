//! Structural validation of emitted C.
//!
//! A cheap end-of-lowering check for the failure classes that string
//! concatenation in the emitter cannot prevent: unbalanced delimiters and
//! duplicate definitions of generated top-level symbols.

use std::collections::HashMap;

/// Function-name prefixes owned by the lowering (not the runtime).
const GENERATED_FN_PREFIXES: &[&str] = &[
    "zz_fn_",
    "zz_closure_",
    "zz_trait_",
    "zz_struct_",
    "zz_enum_",
    "zz_init_",
];

const GENERATED_FN_EXACT: &[&str] = &["zz_main", "zz_call_main", "zz_call_into_main"];

fn is_ident_start(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphabetic()
}

fn is_ident_char(b: u8) -> bool {
    b == b'_' || b.is_ascii_alphanumeric()
}

fn is_generated_fn_name(name: &str) -> bool {
    GENERATED_FN_EXACT.contains(&name) || GENERATED_FN_PREFIXES.iter().any(|p| name.starts_with(p))
}

fn next_non_ws(bytes: &[u8], mut i: usize) -> Option<u8> {
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c => i += 1,
            b => return Some(b),
        }
    }
    None
}

#[derive(Clone)]
struct CondState {
    stack: Vec<(u8, usize, bool)>,
    saw_eq: bool,
    in_typedef: bool,
    pending_fn: Option<(String, usize)>,
    defs: HashMap<String, usize>,
}

/// Check emitted C for balanced `()`, `[]`, `{}` and duplicate top-level
/// definitions of generated `zz_*` symbols.
///
/// Strings, character literals, comments and other preprocessor directives
/// are skipped so braces or quotes inside them do not affect the result.
/// Conditional branches (`#if`/`#else`/`#endif`) are scanned independently
/// because a branch may split a delimiter pair across the directive.
/// Only symbols emitted by lowering are checked for duplicates; the runtime
/// uses `#ifdef` branches with alternative definitions of the same name.
pub(crate) fn check_emitted_c(source: &str) -> Result<(), String> {
    let bytes = source.as_bytes();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut at_line_start = true;
    let mut in_directive = false;
    // (opener byte, line, closes function body)
    let mut stack: Vec<(u8, usize, bool)> = Vec::new();
    let mut saw_eq = false;
    let mut in_typedef = false;
    let mut pending_fn: Option<(String, usize)> = None;
    // Functions and typedefs share C's ordinary identifier namespace.
    let mut defs: HashMap<String, usize> = HashMap::new();
    // State at `#if`/`#ifdef`/`#ifndef`; restored at `#else`/`#elif` so each
    // branch is scanned independently (branches may split delimiters, e.g.
    // `if (a\n#ifdef WIN\n || b) {`).
    let mut conds: Vec<CondState> = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];

        if b == b'\n' {
            line += 1;
            i += 1;
            at_line_start = true;
            in_directive = false;
            continue;
        }
        if in_directive && b == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            line += 1;
            i += 2;
            continue;
        }
        if matches!(b, b' ' | b'\t' | b'\r' | 0x0b | 0x0c) {
            i += 1;
            continue;
        }

        // Comments.
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let start_line = line;
            let mut saw_newline = false;
            i += 2;
            loop {
                if i + 1 >= bytes.len() {
                    return Err(format!(
                        "unterminated block comment opened at line {start_line}"
                    ));
                }
                if bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    i += 2;
                    break;
                }
                if bytes[i] == b'\n' {
                    line += 1;
                    saw_newline = true;
                }
                i += 1;
            }
            if saw_newline {
                at_line_start = true;
            }
            continue;
        }

        // String and character literals.
        if b == b'"' || b == b'\'' {
            let quote = b;
            let kind = if quote == b'"' { "string" } else { "character" };
            let start_line = line;
            i += 1;
            loop {
                if i >= bytes.len() {
                    return Err(format!(
                        "unterminated {kind} literal starting at line {start_line}"
                    ));
                }
                match bytes[i] {
                    b'\\' => {
                        i += 1;
                        if i < bytes.len() {
                            if bytes[i] == b'\n' {
                                line += 1;
                            }
                            i += 1;
                        }
                    }
                    c if c == quote => {
                        i += 1;
                        break;
                    }
                    b'\n' => {
                        return Err(format!(
                            "unterminated {kind} literal starting at line {start_line}"
                        ));
                    }
                    _ => i += 1,
                }
            }
            at_line_start = false;
            continue;
        }

        // Preprocessor directives. Conditional directives snapshot/restore
        // the delimiter stack per branch; other directives (notably
        // `#define` macro bodies) are skipped entirely.
        if b == b'#' && at_line_start && !in_directive {
            i += 1;
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            match &source[start..i] {
                "if" | "ifdef" | "ifndef" => conds.push(CondState {
                    stack: stack.clone(),
                    saw_eq,
                    in_typedef,
                    pending_fn: pending_fn.clone(),
                    defs: defs.clone(),
                }),
                "elif" | "else" => {
                    let Some(snap) = conds.last() else {
                        return Err(format!(
                            "`#{}` without matching `#if` at line {line}",
                            &source[start..i]
                        ));
                    };
                    stack.clone_from(&snap.stack);
                    saw_eq = snap.saw_eq;
                    in_typedef = snap.in_typedef;
                    pending_fn.clone_from(&snap.pending_fn);
                    defs.clone_from(&snap.defs);
                }
                "endif" => {
                    conds
                        .pop()
                        .ok_or_else(|| format!("`#endif` without matching `#if` at line {line}"))?;
                }
                _ => {}
            }
            in_directive = true;
            at_line_start = false;
            continue;
        }
        if in_directive {
            at_line_start = false;
            i += 1;
            continue;
        }
        at_line_start = false;

        match b {
            b'(' | b'[' | b'{' => {
                let is_fn_body = b == b'{' && stack.is_empty() && pending_fn.is_some();
                if is_fn_body {
                    let (name, _) = pending_fn.take().expect("checked above");
                    if let Some(&prev) = defs.get(&name) {
                        return Err(format!(
                            "duplicate definition of `{name}` at line {line} (first defined at line {prev})"
                        ));
                    }
                    defs.insert(name, line);
                } else if b == b'{' && stack.is_empty() {
                    pending_fn = None;
                }
                stack.push((b, line, is_fn_body));
                i += 1;
            }
            b')' | b']' | b'}' => {
                let opener = match b {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                let Some((open, open_line, closes_fn)) = stack.pop() else {
                    return Err(format!("unexpected `{}` at line {line}", b as char));
                };
                if open != opener {
                    return Err(format!(
                        "mismatched `{}` at line {line}: expected `{}` to close `{}` opened at line {open_line}",
                        b as char, open as char, open as char
                    ));
                }
                if stack.is_empty() && closes_fn {
                    saw_eq = false;
                    in_typedef = false;
                    pending_fn = None;
                }
                i += 1;
            }
            b';' if stack.is_empty() => {
                saw_eq = false;
                in_typedef = false;
                pending_fn = None;
                i += 1;
            }
            b'=' if stack.is_empty() => {
                saw_eq = true;
                pending_fn = None;
                i += 1;
            }
            b if is_ident_start(b) => {
                let start = i;
                i += 1;
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                let ident = &source[start..i];
                if stack.is_empty() && !saw_eq {
                    if ident == "typedef" {
                        in_typedef = true;
                    } else if in_typedef
                        && (ident.starts_with("zz_struct_") || ident.starts_with("zz_enum_"))
                    {
                        if let Some(&prev) = defs.get(ident) {
                            return Err(format!(
                                "duplicate definition of `{ident}` at line {line} (first defined at line {prev})"
                            ));
                        }
                        defs.insert(ident.to_string(), line);
                    } else if is_generated_fn_name(ident) && next_non_ws(bytes, i) == Some(b'(') {
                        pending_fn = Some((ident.to_string(), line));
                    }
                }
            }
            _ => i += 1,
        }
    }

    if let Some((open, open_line, _)) = stack.last() {
        return Err(format!(
            "unclosed `{}` opened at line {open_line}",
            *open as char
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn accepts_balanced_delimiters_in_literals_and_comments() {
        let src = r#"
static int f(void) {
    const char *s = "} ) ]";
    const char *t = "escaped \" } brace";
    char c = '{';
    char d = '\'';
    // } stray closing in line comment
    /* { [ ( unbalanced in block comment */
    int a[] = {1, 2, 3};
    return a[0];
}
"#;
        assert_eq!(check_emitted_c(src), Ok(()));
    }

    #[test]
    fn rejects_stray_closing_brace_with_line() {
        let err = check_emitted_c("int f(void) {\n    return 0;\n}\n}\n").unwrap_err();
        assert!(err.contains("unexpected `}`"), "{err}");
        assert!(err.contains("line 4"), "{err}");
    }

    #[test]
    fn rejects_unclosed_opener_at_eof() {
        let err = check_emitted_c("int f(void) {\n    return 0;\n").unwrap_err();
        assert!(err.contains("unclosed `{`"), "{err}");
        assert!(err.contains("line 1"), "{err}");
    }

    #[test]
    fn rejects_mismatched_delimiters() {
        let err = check_emitted_c("int f(void) {\n    int a[2);\n}\n").unwrap_err();
        assert!(err.contains("mismatched `)`"), "{err}");
        assert!(err.contains("line 2"), "{err}");
    }

    #[test]
    fn rejects_unterminated_block_comment() {
        let err = check_emitted_c("int f(void) {\n    /* }").unwrap_err();
        assert!(err.contains("unterminated block comment"), "{err}");
        assert!(err.contains("line 2"), "{err}");
    }

    #[test]
    fn rejects_unterminated_string_literal() {
        let err = check_emitted_c("const char *s = \"oops;\n").unwrap_err();
        assert!(err.contains("unterminated string literal"), "{err}");
    }

    #[test]
    fn prototype_plus_definition_is_allowed() {
        let src = "static zz_value zz_fn_foo(zz_value *args, size_t argc);\n\
                   static zz_value zz_fn_foo(zz_value *args, size_t argc) {\n\
                       return args[0];\n\
                   }\n";
        assert_eq!(check_emitted_c(src), Ok(()));
    }

    #[test]
    fn rejects_duplicate_function_definition() {
        let src = "static zz_value zz_fn_foo(zz_value *args, size_t argc) {\n\
                       return args[0];\n\
                   }\n\
                   static zz_value zz_fn_foo(zz_value *args, size_t argc) {\n\
                       return args[0];\n\
                   }\n";
        let err = check_emitted_c(src).unwrap_err();
        assert!(err.contains("duplicate definition of `zz_fn_foo`"), "{err}");
        assert!(err.contains("line 4"), "{err}");
    }

    #[test]
    fn rejects_duplicate_struct_typedef() {
        let src = "typedef struct {\n\
                       int x;\n\
                   } zz_struct_Foo;\n\
                   \n\
                   typedef struct {\n\
                       int y;\n\
                   } zz_struct_Foo;\n";
        let err = check_emitted_c(src).unwrap_err();
        assert!(
            err.contains("duplicate definition of `zz_struct_Foo`"),
            "{err}"
        );
        assert!(err.contains("line 7"), "{err}");
    }

    #[test]
    fn ignores_preprocessor_directives() {
        let src = "#define OPEN {\n\
                   #define MULTI(x) \\\n\
                       { x }\n\
                   static zz_value zz_fn_ok(zz_value *args, size_t argc) {\n\
                       return args[0];\n\
                   }\n";
        assert_eq!(check_emitted_c(src), Ok(()));
    }

    #[test]
    fn conditional_branches_may_split_delimiters() {
        let src = "static int f(int x, int a, int b) {\n\
                       if (x\n\
                       #ifdef WIN\n\
                           || (a)) {\n\
                       #else\n\
                           || !b) {\n\
                       #endif\n\
                           return 1;\n\
                       }\n\
                       return 0;\n\
                   }\n";
        assert_eq!(check_emitted_c(src), Ok(()));
    }

    fn build_reachable(src: &str) -> (zz_hir::TypedProgram, zz_hir::ReachableSet) {
        let parsed = zz_frontend::parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        build_reachable_from(&parsed.program)
    }

    /// Like [`build_reachable`], but also records source locations so the
    /// lowering emits `#line` directives.
    fn build_reachable_located(
        src: &str,
        file: &str,
    ) -> (zz_hir::TypedProgram, zz_hir::ReachableSet) {
        let parsed = zz_frontend::parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        let (mut pruned, reach) = build_reachable_from(&parsed.program);
        pruned.source_locations = zz_hir::source_locations_for_program(&parsed.program, file, src);
        (pruned, reach)
    }

    fn build_reachable_from(
        program: &zz_frontend::ast::Program,
    ) -> (zz_hir::TypedProgram, zz_hir::ReachableSet) {
        let res = zz_hir::build_program(
            program,
            HashMap::new(),
            zz_stdlib::stdlib_funcs(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        assert!(
            !res.diagnostics
                .iter()
                .any(|d| d.severity == zz_frontend::diag::Severity::Error),
            "type errors: {:?}",
            res.diagnostics
        );
        zz_hir::dce(&res.program, "main")
    }

    fn lower_single(src: &str) -> String {
        let (pruned, reach) = build_reachable(src);
        let lowerer = crate::Lowerer::new(
            reach.funcs.clone(),
            reach.natives.clone(),
            "main".into(),
            pruned,
        );
        lowerer.lower().source
    }

    fn check_units(src: &str) {
        let (pruned, reach) = build_reachable(src);
        let lowerer = crate::Lowerer::new(
            reach.funcs.clone(),
            reach.natives.clone(),
            "main".into(),
            pruned,
        );
        let units = lowerer.lower_units("main", &HashMap::new());
        assert!(!units.units.is_empty());
        for u in &units.units {
            let tu = format!("{}\n{}", u.header, u.code);
            if let Err(err) = check_emitted_c(&tu) {
                panic!("unit `{}` failed validation: {err}", u.ns);
            }
        }
    }

    const SMOKE_CORPUS: &[&str] = &[
        // Globals, floats, strings, top-level statements.
        "x := 42\npi := 3.14\nname := \"hello\"\nprintln(\"{name} {x} {pi}\")\n",
        // Nested closures and captures.
        "base := |x: int| {\n    inner := |y: int| { x + y }\n    inner(5)\n}\nprintln(base(10))\n",
        // Struct + impl methods returning a struct.
        "struct Point { x: int, y: int }\n\
         impl Point {\n\
             func dist(self) -> int { return self.x + self.y }\n\
             func scale(self, f: int) -> Point { return Point{x: self.x * f, y: self.y * f} }\n\
         }\n\
         p := Point{x: 3, y: 4}\n\
         println(p.scale(2).dist())\n",
        // Variable-mode enum + match.
        "enum Shape {\n    Circle(int),\n    Empty,\n}\n\
         func area(s: Shape) -> int {\n\
             return match s {\n\
                 .Circle(r) => r\n\
                 .Empty => 0\n\
             }\n\
         }\n\
         func main() { println(area(Shape.Circle(3))) }\n",
        // Trait dispatcher + bounded generic.
        "trait Draw { func draw(self) -> str }\n\
         struct Circle { r: int }\n\
         impl Draw for Circle {\n\
             func draw(self) -> str { return \"circle:\" + str(self.r) }\n\
         }\n\
         func render<T: Draw>(item: T) -> str { return item.draw() }\n\
         func main() { c := Circle{r: 42}; println(render(c)) }\n",
    ];

    #[test]
    fn smoke_corpus_lowers_to_valid_c() {
        for (i, src) in SMOKE_CORPUS.iter().enumerate() {
            let single = lower_single(src);
            if let Err(err) = check_emitted_c(&single) {
                panic!("single-TU output for corpus item {i} failed validation: {err}");
            }
            check_units(src);
        }
    }

    #[test]
    fn line_directives_map_user_code_and_restore() {
        let src = "func add(a: int, b: int) -> int {\n\
                       return a + b\n\
                   }\n\
                   \n\
                   x := 1\n\
                   println(x)\n\
                   func main() {\n\
                       println(add(1, 2))\n\
                   }\n";
        let (pruned, reach) = build_reachable_located(src, "src/main.zz");
        let check = |source: &str, marker: Option<&str>| {
            for expected in [
                "#line 1 \"src/main.zz\"",
                "#line 2 \"src/main.zz\"",
                "#line 5 \"src/main.zz\"",
                "#line 6 \"src/main.zz\"",
                "#line 7 \"src/main.zz\"",
                "#line 8 \"src/main.zz\"",
                "#line 1 \"<zz-generated>\"",
            ] {
                assert!(
                    source.contains(expected),
                    "missing `{expected}` in lowered C:\n{source}"
                );
            }
            // Directives must stay out of the embedded runtime boilerplate.
            if let Some(marker) = marker {
                let first_line = source.find("#line ").expect("no #line emitted");
                let generated = source.find(marker).expect("generated-code marker missing");
                assert!(
                    first_line > generated,
                    "#line directive leaked into the runtime boilerplate"
                );
            }
            // Runtime conditionals are untouched.
            assert!(source.contains("#if") || source.contains("#ifdef"));
        };
        let lowerer = crate::Lowerer::new(
            reach.funcs.clone(),
            reach.natives.clone(),
            "main".into(),
            pruned.clone(),
        );
        check(&lowerer.lower().source, Some("// ---- generated code ----"));
        // Per-unit lowering emits the same directives inside its code units,
        // never in a shared header.
        let units = lowerer.lower_units("main", &HashMap::new());
        for u in &units.units {
            assert!(
                !u.header.contains("#line "),
                "unit `{}` header carries a #line directive",
                u.ns
            );
        }
        let all_code: String = units
            .units
            .iter()
            .map(|u| format!("{}\n{}", u.header, u.code))
            .collect();
        check(&all_code, None);
    }

    #[test]
    fn line_directives_cover_type_preambles() {
        let src = "struct Point {\n\
                       x: int,\n\
                   }\n\
                   enum Shape.. {\n\
                       Circle(int),\n\
                   }\n\
                   func main() {\n\
                       p := Point{x: 1}\n\
                       println(p.x)\n\
                   }\n";
        let (pruned, reach) = build_reachable_located(src, "src/types.zz");
        let lowerer = crate::Lowerer::new(
            reach.funcs.clone(),
            reach.natives.clone(),
            "main".into(),
            pruned,
        );
        let source = lowerer.lower().source;
        for expected in [
            "#line 1 \"src/types.zz\"",
            "#line 4 \"src/types.zz\"",
            "#line 7 \"src/types.zz\"",
            "#line 8 \"src/types.zz\"",
            "#line 9 \"src/types.zz\"",
        ] {
            assert!(
                source.contains(expected),
                "missing `{expected}` in lowered C:\n{source}"
            );
        }
    }
}
