//! Context-aware autocompletion for ZZ.
//!
//! Four completion modes:
//! 1. **Dot access** (`obj.`) — resolves the object's type and returns its fields.
//! 2. **Scope completion** (bare identifier) — returns visible locals, globals,
//!    functions, structs, and keywords filtered by prefix.
//! 3. **Std root** (`std.`) — lists stdlib modules from the static table, no
//!    import or check result needed.
//! 4. **Import path** (`import std.ma|`) — completes `std.*` module paths
//!    inside import statements.

use std::collections::HashMap;

use tower_lsp::lsp_types::{CompletionItem, CompletionItemKind, CompletionResponse};
use zz_checker::{CheckResult, FuncSig, StructSig, Type};
use zz_frontend::ast::{Expr, Program, Stmt};

use crate::convert::LineIndex;
use crate::lookup::resolve_type_of_expr;

// ── ZZ keywords ──────────────────────────────────────────────────────────

const KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "defer", "else", "enum", "extern", "false", "for", "func",
    "if", "impl", "import", "in", "match", "mut", "none", "pub", "return", "struct", "true",
    "type", "while",
];

/// Primitive type names (`x: int`), always in scope.
const PRIMITIVE_TYPES: &[&str] = &["bool", "float", "int", "str"];

/// Builtin trait bounds (`<T: Num>`), always in scope.
const BUILTIN_BOUNDS: &[&str] = &["Display", "Eq", "Num", "Ord"];

// ── Completion environment ─────────────────────────────────────────────────

/// Filesystem context for path-aware completion. Built per request from
/// the document URI (see the `textDocument/completion` handler); tests
/// pass `None` when the filesystem is irrelevant.
#[derive(Debug, Clone, Default)]
pub struct CompletionEnv {
    /// Directory of the document being completed (for relative imports).
    pub doc_dir: Option<std::path::PathBuf>,
    /// Seed bindings visible to the last check (dep + workspace globals).
    /// `CheckResult.bindings` holds only the file's own lets, so seeded
    /// globals (`lib.pi`) complete from here.
    pub seed_bindings: HashMap<String, Type>,
}

// ── Public API ───────────────────────────────────────────────────────────

/// Build completions for the given cursor position.
pub fn completions_for_position(
    program: &Program,
    source: &str,
    offset: u32,
    check_result: Option<&CheckResult>,
    cenv: Option<&CompletionEnv>,
) -> Option<CompletionResponse> {
    // Plain-text guarantee: no item ever snippet-expands or carries
    // parens — what you see is exactly what gets inserted. (Stray `()`
    // some users see comes from client-side autopairs confirm hooks, not
    // from these items.)
    fn plain(mut items: Vec<CompletionItem>) -> Vec<CompletionItem> {
        for item in &mut items {
            item.insert_text_format = Some(tower_lsp::lsp_types::InsertTextFormat::PLAIN_TEXT);
        }
        items
    }

    // Collection member names are string literals (`commands.get("gre|")`),
    // so they must be recognized before the generic inside-string guard.
    if let Some(items) = collection_get_completions(program, source, offset, cenv) {
        return Some(CompletionResponse::Array(plain(items)));
    }

    let ctx = detect_context(source, offset, cenv)?;
    let items = match ctx {
        CompletionContext::DotAccess {
            obj_name,
            partial_prefix,
        } => dot_access_completions(program, check_result, &obj_name, &partial_prefix, cenv),
        CompletionContext::Scope { partial_prefix } => {
            scope_completions(program, source, check_result, &partial_prefix, offset, cenv)
        }
        CompletionContext::ImportPath {
            partial_prefix,
            replace_start,
        } => import_path_completions(
            source,
            &partial_prefix,
            replace_start,
            offset,
            cenv.and_then(|e| e.doc_dir.clone()),
        ),
        CompletionContext::ImportSelective {
            path,
            partial_prefix,
            replace_start,
        } => selective_member_completions(
            program,
            source,
            &path,
            &partial_prefix,
            replace_start,
            offset,
            check_result,
            cenv,
        ),
        CompletionContext::StructLiteral {
            struct_name,
            partial_prefix,
        } => {
            // Unknown or ambiguous struct (an ordinary block, a call):
            // fall back to scope so blocks never go dark.
            match check_result.and_then(|cr| resolve_struct_key(cr, &struct_name)) {
                Some(key) => struct_items(
                    check_result.expect("key resolved from check_result"),
                    &key,
                    &partial_prefix,
                ),
                None => {
                    scope_completions(program, source, check_result, &partial_prefix, offset, cenv)
                }
            }
        }
    };
    Some(CompletionResponse::Array(plain(items)))
}

/// Resolve extra detail for a completion item.
pub fn resolve_completion_detail(item: &mut CompletionItem, check_result: Option<&CheckResult>) {
    let cr = match check_result {
        Some(cr) => cr,
        None => return,
    };
    if let Some(sig) = zz_checker::lookup_std(&cr.funcs, &item.label) {
        item.detail = Some(format_func_sig(&item.label, sig));
        if let Some(docs) = format_func_docs(sig) {
            item.documentation = Some(tower_lsp::lsp_types::Documentation::String(docs));
        }
    } else if let Some(sig) = cr.structs.get(&item.label) {
        item.detail = Some(format_struct_sig(&item.label, sig));
    }
}

// ── Context detection ────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum CompletionContext {
    DotAccess {
        obj_name: String,
        partial_prefix: String,
    },
    Scope {
        partial_prefix: String,
    },
    ImportPath {
        partial_prefix: String,
        replace_start: usize,
    },
    ImportSelective {
        path: String,
        partial_prefix: String,
        replace_start: usize,
    },
    StructLiteral {
        struct_name: String,
        partial_prefix: String,
    },
}

fn detect_context(
    source: &str,
    offset: u32,
    cenv: Option<&CompletionEnv>,
) -> Option<CompletionContext> {
    // Defensive: clamp out-of-range offsets and floor to a char boundary
    // so a stale client position can never panic the handler.
    let mut offset = (offset as usize).min(source.len());
    while offset > 0 && !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &source[..offset];

    // Import contexts first: `import std.ma|` must not read as dot-access
    // on `std`, and `import std.math(P|` must not read as scope `P`.
    if let Some(kind) = import_completion_at(before, cenv) {
        return Some(match kind {
            ImportCompletionKind::Path {
                partial,
                replace_start,
            } => CompletionContext::ImportPath {
                partial_prefix: partial,
                replace_start,
            },
            ImportCompletionKind::Selective {
                path,
                partial,
                replace_start,
            } => CompletionContext::ImportSelective {
                path,
                partial_prefix: partial,
                replace_start,
            },
        });
    }

    let partial = extract_partial_identifier(before);
    let partial_prefix = partial.clone().unwrap_or_default();

    // String/comment guards come before dot-access: `"math.|"` is text,
    // not a receiver (completion inside a literal is always noise).
    if inside_string_literal(before) {
        return None;
    }
    if inside_line_comment(before) {
        return None;
    }

    let dot_check_offset = before.len() - partial_prefix.len();
    if dot_check_offset > 0 {
        let ch_before_dot = before.as_bytes().get(dot_check_offset - 1).copied();
        if ch_before_dot == Some(b'.') {
            let before_dot = &before[..dot_check_offset - 1];
            if let Some(obj_name) = extract_partial_identifier(before_dot) {
                return Some(CompletionContext::DotAccess {
                    obj_name,
                    partial_prefix,
                });
            }
        }
    }

    // Struct literals (`User{na`, `User{id: 12, na`): field names with
    // types. Ordinary blocks fall through to scope via the unknown-struct
    // fallback in the match arm.
    if let Some((struct_name, field_prefix)) = struct_literal_at(before) {
        return Some(CompletionContext::StructLiteral {
            struct_name,
            partial_prefix: field_prefix,
        });
    }

    Some(CompletionContext::Scope { partial_prefix })
}

fn extract_partial_identifier(text: &str) -> Option<String> {
    let mut end = text.len();
    let bytes = text.as_bytes();
    while end > 0 {
        let ch = bytes[end - 1];
        if ch.is_ascii_alphanumeric() || ch == b'_' {
            end -= 1;
        } else {
            break;
        }
    }
    if end == text.len() {
        return None;
    }
    let word = &text[end..];
    if word.is_empty() {
        None
    } else {
        Some(word.to_string())
    }
}

/// Which import-list context the cursor sits in.
#[derive(Debug, Clone, PartialEq)]
enum ImportCompletionKind {
    /// Inside the module path: `import std.ma|`, `import |`.
    Path {
        partial: String,
        replace_start: usize,
    },
    /// Inside the selective list: `import std.math(P|`, `import std.math(PI, s|`.
    Selective {
        path: String,
        partial: String,
        replace_start: usize,
    },
}

/// Detect import-list completion contexts from the text before the cursor.
///
/// Only fires on the statement's first line (`import ...` with no newline
/// after it) and never inside the closed parens — `import std.math(PI)|`
/// is plain scope again. Returns the byte offset where the replacement
/// should start so items can carry an exact `textEdit`.
fn import_completion_at(
    before: &str,
    cenv: Option<&CompletionEnv>,
) -> Option<ImportCompletionKind> {
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line = &before[line_start..];
    let trimmed = line.trim_start();
    let after_import = trimmed.strip_prefix("import")?;
    // Require a real `import` keyword: `imports`, `importx` must not match.
    if !after_import.is_empty()
        && !after_import.starts_with(char::is_whitespace)
        && !after_import.starts_with('(')
    {
        return None;
    }
    let after = after_import.trim_start();
    let base = line_start + (line.len() - trimmed.len()) + "import".len();
    let after_start = base + (after_import.len() - after.len());

    // Selective list: `import <path>(a, b|`.
    if let Some(paren) = after.find('(') {
        let tail = &after[paren + 1..];
        // Closed or nested parens: the list is over.
        if tail.contains(')') || tail.contains('(') {
            return None;
        }
        // Path token = last whitespace-separated word before `(` —
        // covers `std.math(`, `std.math as m(`, and local `utils(`.
        let path = after[..paren]
            .split_whitespace()
            .last()
            .unwrap_or("")
            .to_string();
        if path.is_empty() {
            return None;
        }
        // Partial = trailing identifier run after the last comma.
        let after_comma = tail.rsplit(',').next().unwrap_or("");
        let segment = after_comma.trim_start();
        let seg_start_in_tail =
            tail.len() - after_comma.len() + (after_comma.len() - segment.len());
        let ident_len = segment
            .char_indices()
            .take_while(|(_, c)| c.is_ascii_alphanumeric() || *c == '_')
            .map(|(i, c)| i + c.len_utf8())
            .last()
            .unwrap_or(0);
        // Trailing junk that is not an identifier prefix (e.g. `as ` with a
        // space, stray quotes) ends the completion context.
        if segment[ident_len..].trim_start().is_empty() {
            let partial = segment[..ident_len].to_string();
            let replace_start = after_start + paren + 1 + seg_start_in_tail;
            return Some(ImportCompletionKind::Selective {
                path,
                partial,
                replace_start,
            });
        }
        return None;
    }

    // Module path: identifier/dot/slash characters only.
    // `std` roots always complete; local paths complete when their first
    // segment resolves beside the document (otherwise `import foo` stays
    // plain scope — nothing to offer yet). Installed package names count
    // as resolvable (prefix match: `import mi` may become `mid`).
    // An empty path (`import |`) offers `std` plus local top-level modules.
    let path_ok = after
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '/');
    if path_ok
        && (after.is_empty()
            || after == "std"
            || after.starts_with("std.")
            || after == "collect"
            || after.starts_with("collect.")
            || {
                let first = after.split(['.', '/']).next().unwrap_or("");
                cenv.and_then(|e| e.doc_dir.clone()).is_some_and(|dir| {
                    !first.is_empty()
                        && (dir.join(first).with_extension("zz").is_file()
                            || dir.join(first).is_dir()
                            || installed_deps(&dir)
                                .iter()
                                .any(|(n, _)| n.starts_with(first)))
                })
            })
    {
        return Some(ImportCompletionKind::Path {
            partial: after.to_string(),
            replace_start: after_start,
        });
    }
    None
}

/// Detect struct-literal field context: `User{`, `User{id: 12, na`,
/// `lib.Point{x:` — an identifier glued to `{` with no braces after.
/// Returns (struct name, field partial). Value positions (`name:` done,
/// digit-led values) and closed literals return None so scope applies.
fn struct_literal_at(before: &str) -> Option<(String, String)> {
    let open = before.rfind('{')?;
    // A closed brace after it means the literal is over.
    if before[open..].contains('}') {
        return None;
    }
    let head = before[..open].trim_end();
    // Identifier (possibly dotted) glued to the brace.
    let mut start = head.len();
    let bytes = head.as_bytes();
    while start > 0 {
        let ch = bytes[start - 1];
        if ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'.' {
            start -= 1;
        } else {
            break;
        }
    }
    let name = &head[start..];
    if name.is_empty()
        || !name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        || name.starts_with('.')
        || name.ends_with('.')
        || name.contains("..")
    {
        return None;
    }
    let segment = before[open + 1..].trim_start();
    let after_comma = segment.rsplit(',').next().unwrap_or("");
    let field_part = after_comma.trim_start();
    // Digit-led values (`id: 12`) are not field names.
    if field_part
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
    {
        return None;
    }
    let partial: String = field_part
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    // Trailing junk past the identifier (`name:`) means value position.
    if !field_part[partial.len()..].trim_start().is_empty() {
        return None;
    }
    Some((name.to_string(), partial))
}

fn inside_string_literal(text: &str) -> bool {
    let mut in_string = false;
    for ch in text.chars() {
        if ch == '"' {
            in_string = !in_string;
        }
    }
    in_string
}

fn inside_line_comment(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'/' && bytes[i + 1] == b'/' {
            return true;
        }
        i += 1;
    }
    false
}

// ── Import path + selective member completions ───────────────────────────

/// Range covering `replace_start..cursor` as an LSP range (for `textEdit`).
fn replace_range(source: &str, replace_start: usize, cursor: u32) -> tower_lsp::lsp_types::Range {
    let index = LineIndex::new(source);
    tower_lsp::lsp_types::Range {
        start: index.offset_to_position(source, replace_start.min(source.len()) as u32),
        end: index.offset_to_position(source, cursor.min(source.len() as u32)),
    }
}

// ── Manifest-declared collections ([collect.*]) ──────────────────────────

/// Nearest project manifest, if the document lives inside one.
fn collection_manifest(
    dir: &std::path::Path,
) -> Option<(std::path::PathBuf, zz_pm::manifest::Manifest)> {
    let root = crate::deps::find_project_root(dir)?;
    let manifest = zz_pm::manifest::Manifest::load(&root.join("zz.toml")).ok()?;
    Some((root, manifest))
}

/// Collection names declared in the document's project manifest.
fn collection_names(dir: &std::path::Path) -> Vec<String> {
    collection_manifest(dir)
        .map(|(_, manifest)| manifest.collections.keys().cloned().collect())
        .unwrap_or_default()
}

/// Resolve an import namespace to its `[collect.<name>]` spec:
/// `import collect.commands as c` → `commands` spec for namespace `c`.
/// Falls back to a manifest key matching the namespace when the import
/// statement is mid-edit and absent from the parsed program.
fn collection_for_namespace(
    program: &Program,
    ns: &str,
    cenv: Option<&CompletionEnv>,
) -> Option<(String, zz_pm::manifest::CollectionSpec)> {
    let dir = cenv?.doc_dir.as_deref()?;
    let (_, manifest) = collection_manifest(dir)?;
    for stmt in &program.stmts {
        if let Stmt::Import { path, alias, .. } = stmt {
            if path.len() == 2 && path[0] == "collect" {
                let imported_ns = alias.as_deref().unwrap_or(path[1].as_str());
                if imported_ns == ns {
                    if let Some(spec) = manifest.collections.get(&path[1]) {
                        return Some((path[1].clone(), spec.clone()));
                    }
                }
            }
        }
    }
    manifest
        .collections
        .get(ns)
        .cloned()
        .map(|spec| (ns.to_string(), spec))
}

/// Find the byte offset of the opening quote when the cursor sits inside an
/// unterminated string literal. `None` outside strings (or after the close).
fn open_string_quote(text: &str) -> Option<usize> {
    let mut open = None;
    let mut escaped = false;
    for (i, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => open = if open.is_some() { None } else { Some(i) },
            '\n' => open = None,
            _ => {}
        }
    }
    open
}

/// Complete member names inside `commands.get("…")`. Returns `None` when
/// the cursor is not in a collection lookup string so ordinary string
/// context stays quiet.
fn collection_get_completions(
    program: &Program,
    source: &str,
    offset: u32,
    cenv: Option<&CompletionEnv>,
) -> Option<Vec<CompletionItem>> {
    let mut offset = (offset as usize).min(source.len());
    while offset > 0 && !source.is_char_boundary(offset) {
        offset -= 1;
    }
    let before = &source[..offset];
    let quote = open_string_quote(before)?;
    let partial = &before[quote + 1..];
    if partial.contains('\n') {
        return None;
    }
    let head = before[..quote].trim_end();
    let dot = head.rfind(".get")?;
    if head[dot + 4..].trim() != "(" {
        return None;
    }
    let receiver = head[..dot].trim_end();
    let start = receiver
        .char_indices()
        .rev()
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '.'))
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let ns = &receiver[start..];
    if ns.is_empty() || ns.starts_with('.') || ns.ends_with('.') {
        return None;
    }
    let (name, spec) = collection_for_namespace(program, ns, cenv)?;
    let (root, _) = collection_manifest(cenv?.doc_dir.as_deref()?)?;
    let members = spec.discover(&root).ok()?;
    let range = replace_range(source, quote + 1, offset as u32);
    let mut items: Vec<CompletionItem> = members
        .into_iter()
        .filter(|member| member.name.starts_with(partial))
        .map(|member| CompletionItem {
            label: member.name.clone(),
            kind: Some(CompletionItemKind::CONSTANT),
            detail: Some(format!("collect.{name} member")),
            text_edit: Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(
                tower_lsp::lsp_types::TextEdit {
                    range,
                    new_text: member.name,
                },
            )),
            ..Default::default()
        })
        .collect();
    items.sort_by(|a, b| a.label.cmp(&b.label));
    Some(items)
}

/// Complete `std.*` module paths inside `import` statements.
///
/// Labels are full dotted paths (`std.math`) with a `textEdit` that replaces
/// exactly the typed path, so clients never double the prefix (`std.std.x`).
fn import_path_completions(
    source: &str,
    partial_prefix: &str,
    replace_start: usize,
    cursor: u32,
    doc_dir: Option<std::path::PathBuf>,
) -> Vec<CompletionItem> {
    let range = replace_range(source, replace_start, cursor);
    let text_edit = |new_text: String| {
        Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(
            tower_lsp::lsp_types::TextEdit { range, new_text },
        ))
    };
    let mut items = Vec::new();
    if partial_prefix.is_empty() {
        items.push(CompletionItem {
            label: "std".to_string(),
            kind: Some(CompletionItemKind::MODULE),
            detail: Some("stdlib root".to_string()),
            text_edit: text_edit("std".to_string()),
            ..Default::default()
        });
        // Local top-level modules beside the document (`utils.zz` → `utils`).
        if let Some(dir) = doc_dir {
            // Manifest collections: `import collect.commands`.
            if !collection_names(&dir).is_empty() {
                items.push(CompletionItem {
                    label: "collect".to_string(),
                    kind: Some(CompletionItemKind::MODULE),
                    detail: Some("zz.toml collections".to_string()),
                    text_edit: text_edit("collect".to_string()),
                    ..Default::default()
                });
            }
            let mut tops = local_tops(&dir);
            tops.sort();
            for top in tops {
                items.push(CompletionItem {
                    label: top.clone(),
                    kind: Some(CompletionItemKind::MODULE),
                    detail: Some("local module".to_string()),
                    text_edit: text_edit(top),
                    ..Default::default()
                });
            }
            // Installed packages from the enclosing project (`zz.toml`
            // + locked versions from `zz.lock`).
            for (name, detail) in installed_deps(&dir) {
                if !items.iter().any(|i| i.label == name) {
                    items.push(CompletionItem {
                        label: name.clone(),
                        kind: Some(CompletionItemKind::MODULE),
                        detail: Some(detail),
                        text_edit: text_edit(name),
                        ..Default::default()
                    });
                }
            }
        }
        return items;
    }
    if partial_prefix == "collect" || partial_prefix.starts_with("collect.") {
        if let Some(dir) = doc_dir {
            for name in collection_names(&dir) {
                let full = format!("collect.{name}");
                if full.starts_with(partial_prefix) {
                    items.push(CompletionItem {
                        label: full.clone(),
                        kind: Some(CompletionItemKind::MODULE),
                        detail: Some("collection (zz.toml)".to_string()),
                        text_edit: text_edit(full),
                        ..Default::default()
                    });
                }
            }
        }
        items.sort_by(|a, b| a.label.cmp(&b.label));
        return items;
    }
    if partial_prefix == "std" || partial_prefix.starts_with("std.") {
        let mut seen = std::collections::HashSet::new();
        for module in zz_stdlib::STDLIB_MODULES {
            let full = format!("std.{module}");
            if full.starts_with(partial_prefix) && seen.insert(full.clone()) {
                items.push(CompletionItem {
                    label: full.clone(),
                    kind: Some(CompletionItemKind::MODULE),
                    detail: Some("stdlib module".to_string()),
                    text_edit: text_edit(full),
                    ..Default::default()
                });
            }
        }
        items.sort_by(|a, b| a.label.cmp(&b.label));
        return items;
    }
    // Local path: complete the last segment against the parent directory
    // (`import math_utils.l|` → `math_utils.lib`). Labels are full dotted
    // paths; the textEdit swaps the whole typed path so prefixes never
    // double. Only resolvable files are offered — the loader accepts
    // nothing else.
    if let Some(ref dir) = doc_dir {
        let (parent, last) = match partial_prefix.rsplit_once('.') {
            Some((p, l)) => (p, l),
            None => ("", partial_prefix),
        };
        let parent_dir = if parent.is_empty() {
            dir.clone()
        } else {
            dir.join(parent.replace('.', "/"))
        };
        if parent_dir.is_dir() {
            let mut names: Vec<String> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&parent_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.extension().is_some_and(|e| e == "zz") {
                        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                            if stem.starts_with(last) {
                                let full = if parent.is_empty() {
                                    stem.to_string()
                                } else {
                                    format!("{parent}.{stem}")
                                };
                                names.push(full);
                            }
                        }
                    }
                    // Descend into matching subdirectories so
                    // `import math_utils|` discovers `math_utils.lib`
                    // (the loader only opens files — dirs alone are
                    // never offered, only their contents).
                    if p.is_dir() {
                        if let Some(sub) = p.file_name().and_then(|s| s.to_str()) {
                            if sub.starts_with(last) {
                                if let Ok(subs) = std::fs::read_dir(&p) {
                                    for sub_entry in subs.flatten() {
                                        let sp = sub_entry.path();
                                        if sp.extension().is_some_and(|e| e == "zz") {
                                            if let Some(stem) =
                                                sp.file_stem().and_then(|s| s.to_str())
                                            {
                                                let full = if parent.is_empty() {
                                                    format!("{sub}.{stem}")
                                                } else {
                                                    format!("{parent}.{sub}.{stem}")
                                                };
                                                names.push(full);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            names.sort();
            names.dedup();
            for full in names {
                items.push(CompletionItem {
                    label: full.clone(),
                    kind: Some(CompletionItemKind::MODULE),
                    detail: Some("local module".to_string()),
                    text_edit: text_edit(full),
                    ..Default::default()
                });
            }
            // Installed packages, bare names only (`import mid|` →
            // `mid`; dotted member paths like `mid.sub` stay future
            // work — they need dep-source harvesting). Labels already
            // offered as local modules win the dedupe.
            if parent.is_empty() {
                for (name, detail) in installed_deps(dir) {
                    if name.starts_with(last) && !items.iter().any(|i| i.label == name) {
                        items.push(CompletionItem {
                            label: name.clone(),
                            kind: Some(CompletionItemKind::MODULE),
                            detail: Some(detail),
                            text_edit: text_edit(name),
                            ..Default::default()
                        });
                    }
                }
            }
        }
    }
    items
}

/// Top-level module stems beside `dir` (`utils.zz` → `utils`).
fn local_tops(dir: &std::path::Path) -> Vec<String> {
    let mut tops = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|e| e == "zz") {
                if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                    tops.push(stem.to_string());
                }
            }
        }
    }
    tops
}

/// Installed packages visible from `dir`: `(name, detail)` pairs from
/// the nearest `zz.toml` at or above `dir`, with locked versions from
/// `zz.lock` when present. Powers dependency-name completion in import
/// paths (`import mid|` → `mid`); member completion inside a package
/// (`mid.|`) stays future work (needs dep-source harvesting).
/// Missing/unreadable manifests yield nothing — never an error.
fn installed_deps(dir: &std::path::Path) -> Vec<(String, String)> {
    // Nearest project root at or above the document.
    let mut root: Option<std::path::PathBuf> = None;
    let mut cursor = Some(dir.to_path_buf());
    while let Some(d) = cursor {
        if d.join("zz.toml").is_file() {
            root = Some(d);
            break;
        }
        cursor = d.parent().map(|p| p.to_path_buf());
    }
    let Some(root) = root else {
        return Vec::new();
    };
    let Ok(manifest) = zz_pm::manifest::Manifest::load(&root.join("zz.toml")) else {
        return Vec::new();
    };
    // Best-effort versions: absent/unreadable locks degrade to the
    // declared requirement instead of hiding the package.
    let lock = zz_pm::lock::Lockfile::load(&root.join("zz.lock")).ok();
    let mut names: Vec<String> = manifest.dependencies.keys().cloned().collect();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let detail = match lock.as_ref().and_then(|l| l.find(&name)) {
                Some(locked) => format!("dependency {}", locked.version),
                None => match manifest.dependencies.get(&name) {
                    Some(zz_pm::manifest::DepSpec::Path(p)) => {
                        format!("dependency (path {})", p.path)
                    }
                    Some(zz_pm::manifest::DepSpec::Git(g)) => {
                        format!("dependency (git {})", g.rev)
                    }
                    Some(zz_pm::manifest::DepSpec::Version(req)) => {
                        format!("dependency ({req})")
                    }
                    None => "dependency".to_string(),
                },
            };
            (name, detail)
        })
        .collect()
}

/// Complete member names inside a selective import list:
/// `import std.math(P|` → `PI`, `sin`, …
///
/// Reads the static stdlib tables (same source the loader seeds from), so
/// answers never depend on check state. Non-`std` paths resolve through the
/// program's import aliases (`m` from `import std.math as m`); anything else
/// yields nothing rather than guessing.
#[allow(clippy::too_many_arguments)]
fn selective_member_completions(
    _program: &Program,
    source: &str,
    path: &str,
    partial_prefix: &str,
    replace_start: usize,
    cursor: u32,
    check_result: Option<&CheckResult>,
    cenv: Option<&CompletionEnv>,
) -> Vec<CompletionItem> {
    // Workspace / dependency namespace: members live in the seeded check
    // result under the import namespace (alias or last segment). The seed
    // is file-based, so it serves even while the current import statement
    // is still being typed — and when the program has no usable import
    // yet, the typed path is harvested on demand (generics included: they
    // deliberately skip bare value seeding, loader parity).
    if path != "std" && !path.starts_with("std.") {
        let ns = path.rsplit('.').next().unwrap_or(path);
        let prefix = format!("{ns}.");
        let range = replace_range(source, replace_start, cursor);
        let edit = |name: &str| {
            Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(
                tower_lsp::lsp_types::TextEdit {
                    range,
                    new_text: name.to_string(),
                },
            ))
        };
        // (label, kind, detail) merged from the check seed and, when the
        // program cannot provide it, a fresh harvest of the typed file.
        let mut members: std::collections::HashMap<String, (CompletionItemKind, String)> =
            std::collections::HashMap::new();
        if let Some(cr) = check_result {
            for key in cr.funcs.keys() {
                if let Some(name) = strip_member(key, ns) {
                    if !name.contains('.') && name.starts_with(partial_prefix) {
                        members
                            .entry(name.to_string())
                            .or_insert((CompletionItemKind::FUNCTION, format!("{ns}.{name}")));
                    }
                }
            }
            for key in cr.structs.keys() {
                if let Some(name) = strip_member(key, ns) {
                    if !name.contains('.') && name.starts_with(partial_prefix) {
                        members
                            .entry(name.to_string())
                            .or_insert((CompletionItemKind::STRUCT, format!("{ns}.{name}")));
                    }
                }
            }
            for (key, ty) in cr.bindings.iter().chain(env_bindings(cenv)) {
                if let Some(name) = key.strip_prefix(&prefix) {
                    if !name.contains('.') && name.starts_with(partial_prefix) {
                        members
                            .entry(name.to_string())
                            .or_insert((CompletionItemKind::VARIABLE, format!("{name}: {ty}")));
                    }
                }
            }
        }
        // On-demand harvest: mid-typing the first import, the program has
        // no import statement to seed from — read the file beside the
        // document directly (cached per keystroke nowhere; target files
        // are small and this path only runs inside import parens).
        if members.is_empty() {
            if let Some(dir) = cenv.and_then(|e| e.doc_dir.clone()) {
                let segs: Vec<String> = path.split('.').map(|s| s.to_string()).collect();
                if let Some(file) = crate::deps::resolve_local_import(&dir, &segs) {
                    let file_ns = segs.last().cloned().unwrap_or_default();
                    let harvested = crate::deps::harvest_workspace_file(
                        &file,
                        &file_ns,
                        None,
                        &zz_stdlib::stdlib_funcs(),
                        0,
                    );
                    let hp = format!("{file_ns}.");
                    for key in harvested.funcs.keys() {
                        if let Some(name) = key.strip_prefix(&hp) {
                            if !name.contains('.') && name.starts_with(partial_prefix) {
                                members.entry(name.to_string()).or_insert((
                                    CompletionItemKind::FUNCTION,
                                    format!("{file_ns}.{name}"),
                                ));
                            }
                        }
                    }
                    for key in harvested.structs.keys() {
                        if let Some(name) = key.strip_prefix(&hp) {
                            if !name.contains('.') && name.starts_with(partial_prefix) {
                                members.entry(name.to_string()).or_insert((
                                    CompletionItemKind::STRUCT,
                                    format!("{file_ns}.{name}"),
                                ));
                            }
                        }
                    }
                    for (key, ty) in &harvested.bindings {
                        if let Some(name) = key.strip_prefix(&hp) {
                            if !name.contains('.') && name.starts_with(partial_prefix) {
                                members.entry(name.to_string()).or_insert((
                                    CompletionItemKind::VARIABLE,
                                    format!("{name}: {ty}"),
                                ));
                            }
                        }
                    }
                }
            }
        }
        let mut items: Vec<CompletionItem> = members
            .into_iter()
            .map(|(name, (kind, detail))| CompletionItem {
                label: name.clone(),
                kind: Some(kind),
                detail: Some(detail),
                text_edit: edit(&name),
                ..Default::default()
            })
            .collect();
        items.sort_by(|a, b| a.label.cmp(&b.label));
        return items;
    }
    if path == "std" {
        return Vec::new();
    }
    let module = match path.strip_prefix("std.") {
        Some(rest) => rest.to_string(),
        None => return Vec::new(),
    };
    let prefix = format!("std.{module}.");
    let range = replace_range(source, replace_start, cursor);
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (key, sig) in zz_stdlib::stdlib_funcs_cached() {
        if let Some(name) = key.strip_prefix(&prefix) {
            if !name.contains('.')
                && name.starts_with(partial_prefix)
                && seen.insert(name.to_string())
            {
                let is_const = zz_stdlib::stdlib_consts_cached().contains_key(key);
                items.push(CompletionItem {
                    label: name.to_string(),
                    kind: Some(if is_const {
                        CompletionItemKind::CONSTANT
                    } else {
                        CompletionItemKind::FUNCTION
                    }),
                    detail: Some(format!("std.{module}.{name}")),
                    text_edit: Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(
                        tower_lsp::lsp_types::TextEdit {
                            range,
                            new_text: name.to_string(),
                        },
                    )),
                    ..Default::default()
                });
                let _ = sig;
            }
        }
    }
    // Constants that have no func entry (defensive: the tables overlap today).
    for key in zz_stdlib::stdlib_consts_cached().keys() {
        if let Some(name) = key.strip_prefix(&prefix) {
            if !name.contains('.')
                && name.starts_with(partial_prefix)
                && seen.insert(name.to_string())
            {
                items.push(CompletionItem {
                    label: name.to_string(),
                    kind: Some(CompletionItemKind::CONSTANT),
                    detail: Some(format!("std.{module}.{name}")),
                    text_edit: Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(
                        tower_lsp::lsp_types::TextEdit {
                            range,
                            new_text: name.to_string(),
                        },
                    )),
                    ..Default::default()
                });
            }
        }
    }
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items
}

/// Complete top-level stdlib module names after a bare `std.`.
///
/// Static table, no check result needed — `std.` can never resolve through
/// imports (no import statement names the `std` namespace itself).
fn std_root_completions(partial_prefix: &str) -> Vec<CompletionItem> {
    let mut seen = std::collections::HashSet::new();
    let mut items = Vec::new();
    for module in zz_stdlib::STDLIB_MODULES {
        // Nested `sqlz.postgres` / `sqlz.mysql` stay hidden at root by
        // design: they complete only under `std.sqlz.*`.
        let top = module.split('.').next().unwrap_or(module);
        if top.starts_with(partial_prefix) && seen.insert(top.to_string()) {
            items.push(CompletionItem {
                label: top.to_string(),
                kind: Some(CompletionItemKind::MODULE),
                detail: Some(format!("stdlib module std.{top}")),
                insert_text: Some(top.to_string()),
                ..Default::default()
            });
        }
    }
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items
}

/// Strip a member key for namespace `ns`, accepting the canonical
/// `std.*` seed spelling as well as the short (import-copied) one.
/// Seeds hold canonical names only (`std.vec.push`), so an unimported
/// `vec.` scan must also match `std.vec.`.
fn strip_member<'a>(key: &'a str, ns: &str) -> Option<&'a str> {
    if let Some(rest) = key.strip_prefix(&format!("{ns}.")) {
        return Some(rest);
    }
    if !ns.starts_with("std.") {
        if let Some(rest) = key.strip_prefix(&format!("std.{ns}.")) {
            return Some(rest);
        }
    }
    None
}

/// Seeded globals snapshot (`lib.pi` from deps/workspace).
/// `CheckResult.bindings` holds only the file's own lets by checker
/// design, so completion unions both sources.
fn env_bindings(cenv: Option<&CompletionEnv>) -> &HashMap<String, Type> {
    static EMPTY: std::sync::LazyLock<HashMap<String, Type>> =
        std::sync::LazyLock::new(HashMap::new);
    cenv.map(|e| &e.seed_bindings).unwrap_or(&EMPTY)
}

/// Resolve a struct name as written at a literal site (`User`,
/// `lib.Point`) to its seed key: exact match first, then any
/// `something.User` suffix (imported namespaces).
fn resolve_struct_key(cr: &CheckResult, name: &str) -> Option<String> {
    if cr.structs.contains_key(name) {
        return Some(name.to_string());
    }
    let mut hit: Option<String> = None;
    for key in cr.structs.keys() {
        if key != name && key.rsplit('.').next() == Some(name) {
            if hit.is_some() {
                return None; // ambiguous — let scope handle it
            }
            hit = Some(key.clone());
        }
    }
    hit
}

// ── Dot access completions ───────────────────────────────────────────────

fn dot_access_completions(
    program: &Program,
    check_result: Option<&CheckResult>,
    obj_name: &str,
    partial_prefix: &str,
    cenv: Option<&CompletionEnv>,
) -> Vec<CompletionItem> {
    // `std.` lists modules from the static table: no import statement ever
    // binds the `std` namespace, so the alias lookup below cannot serve it.
    if obj_name == "std" {
        return std_root_completions(partial_prefix);
    }
    // `import collect.commands` binds a synthesized module namespace whose
    // `get` / `all` functions never live in a struct type.
    if let Some((name, _spec)) = collection_for_namespace(program, obj_name, cenv) {
        let mut items = Vec::new();
        for (label, detail) in [
            ("get", "func get(name: str) -> Option<Entry>"),
            ("all", "func all() -> [Entry]"),
        ] {
            if label.starts_with(partial_prefix) {
                items.push(CompletionItem {
                    label: label.to_string(),
                    kind: Some(CompletionItemKind::METHOD),
                    detail: Some(detail.to_string()),
                    insert_text: Some(label.to_string()),
                    ..Default::default()
                });
            }
        }
        if partial_prefix.is_empty() || "Entry".starts_with(partial_prefix) {
            items.push(CompletionItem {
                label: "Entry".to_string(),
                kind: Some(CompletionItemKind::STRUCT),
                detail: Some(format!("collect.{name} entry")),
                insert_text: Some("Entry".to_string()),
                ..Default::default()
            });
        }
        return items;
    }
    let cr = match check_result {
        Some(cr) => cr,
        None => return Vec::new(),
    };

    // 1. Try struct field access (existing logic).
    let obj_type = resolve_obj_type(program, cr, obj_name);
    let struct_name = match obj_type.clone() {
        Some(Type::Struct(name, _)) => name,
        Some(other) => {
            // Receiver-typed method completions (`str.`, `vec.`, scalar ext
            // methods, ...): list `ns.method` entries from the merged funcs
            // table (inherent → extension → stdlib).
            let nss = match &other {
                Type::Str => vec!["str"],
                Type::Array(_) => vec!["vec"],
                Type::Option(_) => vec!["option"],
                Type::Result(_, _) => vec!["result"],
                Type::Int => vec!["int"],
                Type::Float => vec!["float"],
                Type::Bool => vec!["bool"],
                Type::Response | Type::HttpServer | Type::HttpRequest => vec!["http"],
                Type::TcpStream | Type::TcpListener => vec!["net"],
                Type::Json => vec!["json"],
                Type::Db => vec!["sqlz"],
                Type::Chan => vec!["chan"],
                _ => vec![],
            };
            let mut items: Vec<CompletionItem> = Vec::new();
            for ns in nss {
                for k in cr.funcs.keys() {
                    if let Some(m) = strip_member(k, ns) {
                        if m.starts_with(partial_prefix) && !m.contains('.') {
                            items.push(CompletionItem {
                                label: m.to_string(),
                                kind: Some(CompletionItemKind::METHOD),
                                detail: Some(format!("{ns}.{m}")),
                                insert_text: Some(m.to_string()),
                                ..Default::default()
                            });
                        }
                    }
                }
            }
            if !items.is_empty() {
                items.sort_by(|a, b| a.label.cmp(&b.label));
                items.dedup_by(|a, b| a.label == b.label);
                return items;
            }
            // 2. Not a struct — check if obj_name is an imported stdlib module
            //    alias (e.g. `math` after `import std.math as math`).
            return stdlib_module_completions(program, cr, obj_name, partial_prefix, cenv);
        }
        _ => {
            // 2. Not a struct — check if obj_name is an imported stdlib module
            //    alias (e.g. `math` after `import std.math as math`).
            return stdlib_module_completions(program, cr, obj_name, partial_prefix, cenv);
        }
    };

    struct_items(cr, &struct_name, partial_prefix)
}

/// Field + method items for a resolved struct name. Shared by dot-access
/// (`p.` on a struct value) and struct literals (`User{na|`).
fn struct_items(cr: &CheckResult, struct_name: &str, partial_prefix: &str) -> Vec<CompletionItem> {
    let sig = match cr.structs.get(struct_name) {
        Some(s) => s,
        None => return Vec::new(),
    };

    let mut items: Vec<CompletionItem> = sig
        .fields
        .iter()
        .filter(|(fname, _)| fname.starts_with(partial_prefix))
        .map(|(fname, fty)| CompletionItem {
            label: fname.clone(),
            kind: Some(CompletionItemKind::FIELD),
            detail: Some(format!("{fname}: {fty}")),
            insert_text: Some(fname.clone()),
            ..Default::default()
        })
        .collect();
    // Struct methods (inherent + extensions, merged in `funcs`).
    for k in cr.funcs.keys() {
        if let Some(m) = strip_member(k, struct_name) {
            if m.starts_with(partial_prefix) && !m.contains('.') {
                items.push(CompletionItem {
                    label: m.to_string(),
                    kind: Some(CompletionItemKind::METHOD),
                    detail: Some(format!("{struct_name}.{m}")),
                    insert_text: Some(m.to_string()),
                    ..Default::default()
                });
            }
        }
    }
    items.sort_by(|a, b| a.label.cmp(&b.label));
    items
}

/// Provide completions for module access (`math.`, `table.`, …).
///
/// When the user types `math.`, look up the import alias in the AST and
/// provide all functions from the corresponding module — stdlib namespaces
/// and harvested dependency namespaces alike.
fn stdlib_module_completions(
    program: &Program,
    cr: &CheckResult,
    obj_name: &str,
    partial_prefix: &str,
    cenv: Option<&CompletionEnv>,
) -> Vec<CompletionItem> {
    // Find the stdlib module for this alias.
    let module = find_stdlib_module_for_alias(program, obj_name);
    let module = match module {
        Some(m) => m,
        None => return Vec::new(),
    };

    // The checker registers functions as `math.abs`, `math.floor`, etc.
    // using the module's own name.  When the user uses an alias like
    // `import std.math as m`, we need to match against `math.*` keys and
    // present them as `m.*` completions.
    //
    // The import namespace itself is also tried: `import std.sqlz.postgres
    // as pg` registers `pg.connect`, so `pg.` completes from the `pg.`
    // prefix (likewise any other alias).
    let prefixes = [format!("{module}."), format!("{obj_name}.")];
    let _user_prefix = format!("{obj_name}.");
    let mut items: Vec<CompletionItem> = cr
        .funcs
        .keys()
        .filter_map(|k| {
            prefixes
                .iter()
                .find(|p| k.starts_with(p.as_str()))
                .map(|p| k[p.len()..].to_string())
        })
        .map(|func_name| CompletionItem {
            label: func_name.clone(),
            kind: Some(CompletionItemKind::FUNCTION),
            detail: Some(format!("{obj_name}.{func_name}")),
            documentation: Some(tower_lsp::lsp_types::Documentation::String(format!(
                "std.{module}.{func_name}"
            ))),
            insert_text: Some(func_name),
            ..Default::default()
        })
        .filter(|item| item.label.starts_with(partial_prefix))
        .collect();

    // Structs, type aliases, enums and globals under the same namespace
    // (`lib.Point`, `lib.VERSION`, …): `lib.` must serve everything `pub`.
    for (key, sig) in &cr.structs {
        if let Some(name) = prefixes.iter().find_map(|p| key.strip_prefix(p.as_str())) {
            if !name.contains('.') && name.starts_with(partial_prefix) {
                items.push(CompletionItem {
                    label: name.to_string(),
                    kind: Some(CompletionItemKind::STRUCT),
                    detail: Some(format_struct_sig(name, sig)),
                    insert_text: Some(name.to_string()),
                    ..Default::default()
                });
            }
        }
    }
    for (key, sig) in &cr.aliases {
        if let Some(name) = prefixes.iter().find_map(|p| key.strip_prefix(p.as_str())) {
            if !name.contains('.') && name.starts_with(partial_prefix) {
                items.push(CompletionItem {
                    label: name.to_string(),
                    kind: Some(CompletionItemKind::STRUCT),
                    detail: Some(format!("type {name} = {}", sig.target)),
                    insert_text: Some(name.to_string()),
                    ..Default::default()
                });
            }
        }
    }
    for (key, sig) in &cr.enums {
        if let Some(name) = prefixes.iter().find_map(|p| key.strip_prefix(p.as_str())) {
            if !name.contains('.') && name.starts_with(partial_prefix) {
                items.push(CompletionItem {
                    label: name.to_string(),
                    kind: Some(CompletionItemKind::ENUM),
                    detail: Some(format!("enum {name} ({} variants)", sig.variants.len())),
                    insert_text: Some(name.to_string()),
                    ..Default::default()
                });
            }
        }
    }
    for (name, ty) in cr.bindings.iter().chain(env_bindings(cenv)) {
        if let Some(short) = prefixes.iter().find_map(|p| name.strip_prefix(p.as_str())) {
            if !short.contains('.') && short.starts_with(partial_prefix) {
                items.push(CompletionItem {
                    label: short.to_string(),
                    kind: Some(CompletionItemKind::VARIABLE),
                    detail: Some(format!("{short}: {ty}")),
                    insert_text: Some(short.to_string()),
                    ..Default::default()
                });
            }
        }
    }

    items.sort_by(|a, b| a.label.cmp(&b.label));
    items.dedup_by(|a, b| a.label == b.label);
    items
}

/// Walk the AST import statements to find which stdlib module an alias
/// maps to.  For example, `import std.math as math` maps alias `math`
/// to module `math`.
///
/// Falls back to the alias itself when some import statement binds it
/// (`import table` → `table`): dependency and local namespaces carry
/// their members under that prefix in the check seed, so `table.`
/// completes even though no `std.*` path is involved.
fn find_stdlib_module_for_alias(program: &Program, alias: &str) -> Option<String> {
    let mut fallback: Option<String> = None;
    for stmt in &program.stmts {
        if let Stmt::Import {
            path,
            alias: import_alias,
            ..
        } = stmt
        {
            // The effective namespace is the import alias, or the last
            // path segment if no explicit alias.
            let ns = import_alias
                .as_ref()
                .cloned()
                .or_else(|| path.last().cloned())
                .unwrap_or_default();
            if ns == alias {
                // Extract the module name from the path
                // (`std.math` → `math`, `std.sqlz.postgres` →
                // `sqlz.postgres`).
                if path.len() >= 2 && path[0] == "std" {
                    return Some(path[1..].join("."));
                }
                // Direct import like `import math` — assume it's a stdlib module.
                if path.len() == 1 && zz_stdlib::STDLIB_MODULES.contains(&path[0].as_str()) {
                    return Some(path[0].clone());
                }
                fallback = Some(ns);
            }
        }
    }
    fallback
}

fn resolve_obj_type(program: &Program, cr: &CheckResult, name: &str) -> Option<Type> {
    // 1. Check bindings.
    if let Some(ty) = cr.bindings.get(name) {
        return Some(ty.clone());
    }
    // 2. Check function name (canonical fallback: seeds are `std.*` only).
    if let Some(sig) = zz_checker::lookup_std(&cr.funcs, name) {
        return Some(func_sig_to_type(sig));
    }
    // 3. Check struct name.
    if let Some(sig) = cr.structs.get(name) {
        // Generic parameters stay symbolic in hovers (`Box<T>`).
        let args = sig
            .generics
            .iter()
            .map(|g| Type::Named(g.clone()))
            .collect();
        return Some(Type::Struct(name.to_string(), args));
    }
    // 4. Walk AST for Decl.
    for stmt in &program.stmts {
        if let Stmt::Decl {
            name: ident, value, ..
        } = stmt
        {
            if ident.name == name {
                return resolve_type_of_expr(program, cr, value);
            }
        }
    }
    // 5. Check function params.
    for stmt in &program.stmts {
        if let Stmt::Func { params, body, .. } = stmt {
            for param in params {
                if param.name.name == name {
                    if let Some(ref ty) = param.ty {
                        return Some(type_from_annotation(ty));
                    }
                    return Some(Type::Unit);
                }
            }
            if let Some(ty) = find_local_in_block(body, name, cr) {
                return Some(ty);
            }
        }
    }
    None
}

fn find_local_in_block(
    block: &zz_frontend::ast::Block,
    name: &str,
    cr: &CheckResult,
) -> Option<Type> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Decl {
                name: ident, value, ..
            } => {
                if ident.name == name {
                    return resolve_type_of_expr(
                        &Program {
                            stmts: vec![],
                            span: zz_frontend::span::Span::new(0, 0),
                        },
                        cr,
                        value,
                    );
                }
            }
            Stmt::For { vars, body, .. } => {
                for v in vars {
                    if v.name == name {
                        return Some(Type::Unit);
                    }
                }
                if let Some(ty) = find_local_in_block(body, name, cr) {
                    return Some(ty);
                }
            }
            Stmt::Expr(Expr::If { then, els, .. }) => {
                if let Some(ty) = find_local_in_block(then, name, cr) {
                    return Some(ty);
                }
                if let Some(Expr::Block(b)) = els.as_deref() {
                    if let Some(ty) = find_local_in_block(b, name, cr) {
                        return Some(ty);
                    }
                }
            }
            Stmt::Expr(Expr::While { body, .. }) => {
                if let Some(ty) = find_local_in_block(body, name, cr) {
                    return Some(ty);
                }
            }
            Stmt::Expr(Expr::Match { arms, .. }) => {
                for arm in arms {
                    if let Expr::Block(b) = &arm.body {
                        if let Some(ty) = find_local_in_block(b, name, cr) {
                            return Some(ty);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

// ── Scope completions ────────────────────────────────────────────────────

/// Ranking tiers for scope completion (lower serves first). Frequency
/// within a tier comes from whole-word use counts in the buffer, so a
/// file's own vocabulary floats above the stdlib without any
/// persistence or protocol extensions.
const TIER_LOCAL: u8 = 0;
const TIER_IMPORTED: u8 = 1;
const TIER_GLOBAL: u8 = 2;
const TIER_LANGUAGE: u8 = 3;

/// Sort tiered items by (tier, use frequency, label) and stamp the
/// protocol `sortText` so every client renders the same order.
fn rank_scope_items(ranked: Vec<(u8, CompletionItem)>, source: &str) -> Vec<CompletionItem> {
    // Whole-word counts over identifier characters.
    let mut counts: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut current = String::new();
    for ch in source.chars().chain(std::iter::once(' ')) {
        if ch.is_alphanumeric() || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            *counts.entry(std::mem::take(&mut current)).or_insert(0) += 1;
        }
    }
    let mut ranked = ranked;
    ranked.sort_by(|a, b| {
        let fa = counts.get(a.1.label.as_str()).copied().unwrap_or(0);
        let fb = counts.get(b.1.label.as_str()).copied().unwrap_or(0);
        (a.0, std::cmp::Reverse(fa), &a.1.label).cmp(&(b.0, std::cmp::Reverse(fb), &b.1.label))
    });
    ranked
        .into_iter()
        .map(|(tier, mut item)| {
            let freq = counts
                .get(item.label.as_str())
                .copied()
                .unwrap_or(0)
                .min(9999);
            item.sort_text = Some(format!("{tier:01}:{:04}:{}", 9999 - freq, item.label));
            item
        })
        .collect()
}

fn scope_completions(
    program: &Program,
    source: &str,
    check_result: Option<&CheckResult>,
    partial_prefix: &str,
    offset: u32,
    cenv: Option<&CompletionEnv>,
) -> Vec<CompletionItem> {
    let mut ranked: Vec<(u8, CompletionItem)> = Vec::new();
    let seen =
        |ranked: &[(u8, CompletionItem)], label: &str| ranked.iter().any(|(_, i)| i.label == label);

    // Keywords.
    for kw in KEYWORDS {
        if kw.starts_with(partial_prefix) {
            ranked.push((
                TIER_LANGUAGE,
                CompletionItem {
                    label: kw.to_string(),
                    kind: Some(CompletionItemKind::KEYWORD),
                    detail: Some("keyword".to_string()),
                    ..Default::default()
                },
            ));
        }
    }

    // Primitive types and builtin trait bounds: always in scope, so they
    // complete in type positions (`x: in|`, `<T: N|`) as well as value
    // positions (harmless there — the checker rejects misuse).
    for ty in PRIMITIVE_TYPES {
        if ty.starts_with(partial_prefix) {
            ranked.push((
                TIER_LANGUAGE,
                CompletionItem {
                    label: ty.to_string(),
                    kind: Some(CompletionItemKind::CLASS),
                    detail: Some("builtin type".to_string()),
                    ..Default::default()
                },
            ));
        }
    }
    for bound in BUILTIN_BOUNDS {
        if bound.starts_with(partial_prefix) {
            ranked.push((
                TIER_LANGUAGE,
                CompletionItem {
                    label: bound.to_string(),
                    kind: Some(CompletionItemKind::INTERFACE),
                    detail: Some("builtin bound".to_string()),
                    ..Default::default()
                },
            ));
        }
    }

    // Generic parameters of the enclosing function (`func min<T: Num>(`
    // → `T` completes in the body and signature). Span containment on
    // the cursor offset; innermost wins for nested closures.
    let mut generic_names: Vec<String> = Vec::new();
    for stmt in &program.stmts {
        if let Stmt::Func { generics, span, .. } = stmt {
            if offset >= span.start && offset <= span.end {
                generic_names = generics.iter().map(|g| g.name.name.clone()).collect();
            }
        }
    }
    for name in &generic_names {
        if name.starts_with(partial_prefix) && !seen(&ranked, name) {
            ranked.push((
                TIER_LOCAL,
                CompletionItem {
                    label: name.clone(),
                    kind: Some(CompletionItemKind::TYPE_PARAMETER),
                    detail: Some("generic parameter".to_string()),
                    ..Default::default()
                },
            ));
        }
    }

    if let Some(cr) = check_result {
        // Global functions.
        for name in cr.funcs.keys() {
            if name.starts_with(partial_prefix) {
                ranked.push((
                    TIER_GLOBAL,
                    CompletionItem {
                        label: name.clone(),
                        kind: Some(CompletionItemKind::FUNCTION),
                        detail: Some(format!("func {name}")),
                        ..Default::default()
                    },
                ));
            }
        }
        // Global structs.
        for name in cr.structs.keys() {
            if name.starts_with(partial_prefix) {
                ranked.push((
                    TIER_GLOBAL,
                    CompletionItem {
                        label: name.clone(),
                        kind: Some(CompletionItemKind::STRUCT),
                        detail: Some(format!("struct {name}")),
                        ..Default::default()
                    },
                ));
            }
        }
        // Own-file lets outrank seeded dep/workspace globals.
        for (name, ty) in cr.bindings.iter() {
            if name.starts_with(partial_prefix) {
                ranked.push((
                    TIER_LOCAL,
                    CompletionItem {
                        label: name.clone(),
                        kind: Some(CompletionItemKind::VARIABLE),
                        detail: Some(format!("{name}: {ty}")),
                        ..Default::default()
                    },
                ));
            }
        }
        for (name, ty) in env_bindings(cenv) {
            if name.starts_with(partial_prefix) && !seen(&ranked, name) {
                ranked.push((
                    TIER_IMPORTED,
                    CompletionItem {
                        label: name.clone(),
                        kind: Some(CompletionItemKind::VARIABLE),
                        detail: Some(format!("{name}: {ty}")),
                        ..Default::default()
                    },
                ));
            }
        }
    }

    // Selectively-imported generics (`import utils.lib(area)`): no bare
    // value binding exists by loader design, yet bare CALLS typecheck via
    // the checker's import-alias maps — so the bare name must complete in
    // scope too. Non-generics already seed bare names; only fill the gap
    // where the qualified signature exists but no bare item does.
    if let Some(cr) = check_result {
        for stmt in &program.stmts {
            let Stmt::Import {
                path,
                alias,
                items: import_items,
                ..
            } = stmt
            else {
                continue;
            };
            if import_items.is_empty() {
                continue;
            }
            if path.first().map(String::as_str) == Some("std") {
                continue;
            }
            let ns = alias
                .as_ref()
                .cloned()
                .or_else(|| path.last().cloned())
                .unwrap_or_default();
            if ns.is_empty() {
                continue;
            }
            for item in import_items {
                let zz_frontend::ast::ImportItem::Named {
                    name, alias: ia, ..
                } = item
                else {
                    continue;
                };
                let target = ia.clone().unwrap_or_else(|| name.clone());
                if !target.starts_with(partial_prefix) {
                    continue;
                }
                if seen(&ranked, &target) {
                    continue;
                }
                let qualified = format!("{ns}.{name}");
                if zz_checker::lookup_std(&cr.funcs, &qualified).is_some() {
                    ranked.push((
                        TIER_IMPORTED,
                        CompletionItem {
                            label: target.clone(),
                            kind: Some(CompletionItemKind::FUNCTION),
                            detail: Some(format!("{qualified} (selective)")),
                            ..Default::default()
                        },
                    ));
                }
            }
        }
    }

    // Stdlib module names (as imported aliases).
    for stmt in &program.stmts {
        if let Stmt::Import {
            path,
            alias: import_alias,
            ..
        } = stmt
        {
            let ns = import_alias
                .as_ref()
                .cloned()
                .or_else(|| path.last().cloned())
                .unwrap_or_default();
            if ns.starts_with(partial_prefix) {
                ranked.push((
                    TIER_IMPORTED,
                    CompletionItem {
                        label: ns.clone(),
                        kind: Some(CompletionItemKind::MODULE),
                        detail: Some(format!("import {}", path.join("."))),
                        ..Default::default()
                    },
                ));
            }
        }
    }

    // The `std` root itself: typing `st` should discover the stdlib
    // (`std.` then lists modules). Needs no import.
    if "std".starts_with(partial_prefix) {
        ranked.push((
            TIER_IMPORTED,
            CompletionItem {
                label: "std".to_string(),
                kind: Some(CompletionItemKind::MODULE),
                detail: Some("stdlib root — `std.<module>`".to_string()),
                ..Default::default()
            },
        ));
    }

    // Local names from AST.
    collect_local_names(program, &mut ranked, partial_prefix);

    // Deduplicate by label, keeping the best (lowest) tier, then rank.
    ranked.sort_by(|a, b| (a.0, &a.1.label).cmp(&(b.0, &b.1.label)));
    ranked.dedup_by(|a, b| a.1.label == b.1.label);
    rank_scope_items(ranked, source)
}

fn collect_local_names(program: &Program, ranked: &mut Vec<(u8, CompletionItem)>, prefix: &str) {
    for stmt in &program.stmts {
        collect_locals_in_stmt(stmt, ranked, prefix);
    }
}

fn collect_locals_in_stmt(stmt: &Stmt, ranked: &mut Vec<(u8, CompletionItem)>, prefix: &str) {
    match stmt {
        Stmt::Func { params, body, .. } => {
            for param in params {
                if param.name.name.starts_with(prefix) {
                    let detail = match &param.ty {
                        Some(ty) => format!("param: {ty:?}"),
                        None => "param".to_string(),
                    };
                    ranked.push((
                        TIER_LOCAL,
                        CompletionItem {
                            label: param.name.name.clone(),
                            kind: Some(CompletionItemKind::VARIABLE),
                            detail: Some(detail),
                            insert_text: Some(param.name.name.clone()),
                            ..Default::default()
                        },
                    ));
                }
            }
            collect_locals_in_block(body, ranked, prefix);
        }
        Stmt::Decl { name, .. } => {
            if name.name.starts_with(prefix) {
                ranked.push((
                    TIER_LOCAL,
                    CompletionItem {
                        label: name.name.clone(),
                        kind: Some(CompletionItemKind::VARIABLE),
                        detail: Some(format!("let {}", name.name)),
                        insert_text: Some(name.name.clone()),
                        ..Default::default()
                    },
                ));
            }
        }
        Stmt::For { vars, body, .. } => {
            for v in vars {
                if v.name.starts_with(prefix) {
                    ranked.push((
                        TIER_LOCAL,
                        CompletionItem {
                            label: v.name.clone(),
                            kind: Some(CompletionItemKind::VARIABLE),
                            detail: Some(format!("for var {}", v.name)),
                            insert_text: Some(v.name.clone()),
                            ..Default::default()
                        },
                    ));
                }
            }
            collect_locals_in_block(body, ranked, prefix);
        }
        Stmt::Expr(expr) => collect_locals_in_expr(expr, ranked, prefix),
        _ => {}
    }
}

fn collect_locals_in_block(
    block: &zz_frontend::ast::Block,
    ranked: &mut Vec<(u8, CompletionItem)>,
    prefix: &str,
) {
    for stmt in &block.stmts {
        collect_locals_in_stmt(stmt, ranked, prefix);
    }
}

fn collect_locals_in_expr(expr: &Expr, ranked: &mut Vec<(u8, CompletionItem)>, prefix: &str) {
    match expr {
        Expr::Block(b) => collect_locals_in_block(b, ranked, prefix),
        Expr::If { then, els, .. } => {
            collect_locals_in_block(then, ranked, prefix);
            if let Some(Expr::Block(b)) = els.as_deref() {
                collect_locals_in_block(b, ranked, prefix);
            }
        }
        Expr::While { body, .. } => collect_locals_in_block(body, ranked, prefix),
        Expr::Match { arms, .. } => {
            for arm in arms {
                if let Expr::Block(b) = &arm.body {
                    collect_locals_in_block(b, ranked, prefix);
                }
            }
        }
        Expr::IfLet { then, els, .. } => {
            collect_locals_in_block(then, ranked, prefix);
            if let Some(Expr::Block(b)) = els.as_deref() {
                collect_locals_in_block(b, ranked, prefix);
            }
        }
        _ => {}
    }
}

// ── Formatting helpers ───────────────────────────────────────────────────

fn format_func_sig(name: &str, sig: &FuncSig) -> String {
    let params: Vec<String> = sig
        .params
        .iter()
        .map(|(n, t)| format!("{n}: {t}"))
        .collect();
    format!("func {name}({}) -> {}", params.join(", "), sig.ret)
}

fn format_func_docs(sig: &FuncSig) -> Option<String> {
    let params: Vec<String> = sig
        .params
        .iter()
        .map(|(n, t)| format!("{n}: {t}"))
        .collect();
    Some(format!(
        "```zz\nfunc({}) -> {}\n```",
        params.join(", "),
        sig.ret
    ))
}

fn format_struct_sig(name: &str, sig: &StructSig) -> String {
    let fields: Vec<String> = sig
        .fields
        .iter()
        .map(|(n, t)| format!("{n}: {t}"))
        .collect();
    format!("struct {name} {{ {} }}", fields.join(", "))
}

fn func_sig_to_type(sig: &FuncSig) -> Type {
    let params: Vec<Type> = sig.params.iter().map(|(_, t)| t.clone()).collect();
    Type::Func(params, Box::new(sig.ret.clone()))
}

fn type_from_annotation(ty: &zz_frontend::ast::Ty) -> Type {
    use zz_frontend::ast::TyKind;
    match &ty.kind {
        TyKind::Named(name, _generics) => {
            let name = name.clone();
            match name.as_str() {
                "int" => Type::Int,
                "float" => Type::Float,
                "bool" => Type::Bool,
                "str" => Type::Str,
                "void" | "unit" => Type::Unit,
                _ => Type::Struct(name, Vec::new()),
            }
        }
        TyKind::Int => Type::Int,
        TyKind::Float => Type::Float,
        TyKind::Bool => Type::Bool,
        TyKind::Str => Type::Str,
        TyKind::Unit => Type::Unit,
        TyKind::Array(inner) => Type::Array(Box::new(type_from_annotation(inner))),
        _ => Type::Unit,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use zz_checker::check_program;
    use zz_frontend::parse;

    fn check(source: &str) -> (Program, Option<CheckResult>) {
        let parsed = parse(source);
        let cr = check_program(
            &parsed.program,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        (parsed.program, Some(cr))
    }

    /// Check with stdlib functions registered (for stdlib module tests).
    fn check_with_stdlib(source: &str) -> (Program, Option<CheckResult>) {
        let parsed = parse(source);
        let mut funcs = zz_stdlib::stdlib_funcs();
        // Register each stdlib module under its own name (e.g. math.abs).
        for module in zz_stdlib::STDLIB_MODULES {
            let _ = zz_stdlib::register_module_namespace(
                module,
                module,
                &mut funcs,
                &mut std::collections::HashMap::new(),
            );
        }
        let cr = check_program(
            &parsed.program,
            HashMap::new(),
            funcs,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        (parsed.program, Some(cr))
    }

    // ── Context detection ─────────────────────────────────────────────

    #[test]
    fn detect_scope_empty_prefix() {
        let src = "x := 1\n";
        let ctx = detect_context(src, src.len() as u32, None);
        assert_eq!(
            ctx,
            Some(CompletionContext::Scope {
                partial_prefix: "".into()
            })
        );
    }

    #[test]
    fn detect_scope_partial() {
        let src = "xy := 1\nxz := 2\n";
        let ctx = detect_context(src, 2, None);
        assert_eq!(
            ctx,
            Some(CompletionContext::Scope {
                partial_prefix: "xy".into()
            })
        );
    }

    #[test]
    fn detect_dot_access() {
        let src = "struct Point { x: int }\np := Point{ x: 1 }\np.";
        let ctx = detect_context(src, src.len() as u32, None);
        assert_eq!(
            ctx,
            Some(CompletionContext::DotAccess {
                obj_name: "p".into(),
                partial_prefix: "".into(),
            })
        );
    }

    #[test]
    fn detect_dot_access_with_partial() {
        let src = "struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }\np.x";
        let ctx = detect_context(src, src.len() as u32, None);
        assert_eq!(
            ctx,
            Some(CompletionContext::DotAccess {
                obj_name: "p".into(),
                partial_prefix: "x".into(),
            })
        );
    }

    #[test]
    fn detect_inside_string_returns_none() {
        let src = r#"x := "hello world""#;
        let ctx = detect_context(src, 12, None);
        assert_eq!(ctx, None);
    }

    // ── Scope completions ─────────────────────────────────────────────

    #[test]
    fn scope_keywords() {
        let src = "x := 1\n";
        let (program, cr) = check(src);
        let items = scope_completions(&program, src, cr.as_ref(), "ret", src.len() as u32, None);
        assert!(items.iter().any(|i| i.label == "return"));
        assert!(!items.iter().any(|i| i.label == "func"));
    }

    #[test]
    fn scope_globals() {
        let src = "func add(a: int, b: int) -> int { return a + b }\nx := 1\nxy := 2\n";
        let (program, cr) = check(src);
        let items = scope_completions(&program, src, cr.as_ref(), "x", src.len() as u32, None);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"x"));
        assert!(labels.contains(&"xy"));
        assert!(!labels.contains(&"add"));
    }

    #[test]
    fn scope_local_params() {
        let src = "func f(param_a: int) -> int {\n  let local_b = param_a\n  return local_b\n}\n";
        let (program, cr) = check(src);
        let items = scope_completions(&program, src, cr.as_ref(), "par", src.len() as u32, None);
        assert!(items.iter().any(|i| i.label == "param_a"));
    }

    #[test]
    fn scope_local_let() {
        let src = "alpha := 1\nbeta := 2\n";
        let (program, cr) = check(src);
        let items = scope_completions(&program, src, cr.as_ref(), "al", src.len() as u32, None);
        assert!(items.iter().any(|i| i.label == "alpha"));
        assert!(!items.iter().any(|i| i.label == "beta"));
    }

    // ── Dot access completions ────────────────────────────────────────

    #[test]
    fn dot_access_struct_fields() {
        let src = "struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }\np.";
        let (program, cr) = check(src);
        let items = dot_access_completions(&program, cr.as_ref(), "p", "", None);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"x"));
        assert!(labels.contains(&"y"));
        assert!(items
            .iter()
            .all(|i| i.kind == Some(CompletionItemKind::FIELD)));
    }

    #[test]
    fn dot_access_partial_filter() {
        let src = "struct Point { x: int, y: int, z: int }\np := Point{ x: 1, y: 2, z: 3 }\np.x";
        let (program, cr) = check(src);
        let items = dot_access_completions(&program, cr.as_ref(), "p", "x", None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "x");
    }

    #[test]
    fn dot_access_non_struct_returns_empty() {
        let src = "x := 42\nx.";
        let (program, cr) = check(src);
        let items = dot_access_completions(&program, cr.as_ref(), "x", "", None);
        assert!(items.is_empty());
    }

    // ── Full completion pipeline ──────────────────────────────────────

    #[test]
    fn completions_for_position_scope() {
        let src = "myvar := 1\n";
        let (program, cr) = check(src);
        let resp = completions_for_position(&program, src, src.len() as u32, cr.as_ref(), None);
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        assert!(items.iter().any(|i| i.label == "myvar"));
    }

    #[test]
    fn completions_for_position_dot() {
        let src = "struct Foo { bar: int }\nf := Foo{ bar: 1 }\nf.";
        let (program, cr) = check(src);
        let resp = completions_for_position(&program, src, src.len() as u32, cr.as_ref(), None);
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        assert!(items.iter().any(|i| i.label == "bar"));
    }

    // ── Prefix matching ───────────────────────────────────────────────

    #[test]
    fn prefix_filtering() {
        let src =
            "struct Abc { a1: int, b1: int, a2: int }\nobj := Abc{ a1: 1, b1: 2, a2: 3 }\nobj.a";
        let (program, cr) = check(src);
        let resp = completions_for_position(&program, src, src.len() as u32, cr.as_ref(), None);
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"a1"));
        assert!(labels.contains(&"a2"));
        assert!(!labels.contains(&"b1"));
    }

    // ── Stdlib module completions ─────────────────────────────────────

    #[test]
    fn stdlib_module_dot_access() {
        let src = "import std.math\nmath.";
        let (program, cr) = check_with_stdlib(src);
        let resp = completions_for_position(&program, src, src.len() as u32, cr.as_ref(), None);
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"abs"), "expected 'abs' in {labels:?}");
        assert!(labels.contains(&"floor"), "expected 'floor' in {labels:?}");
        assert!(labels.contains(&"ceil"), "expected 'ceil' in {labels:?}");
        assert!(labels.contains(&"sqrt"), "expected 'sqrt' in {labels:?}");
        assert!(labels.contains(&"pow"), "expected 'pow' in {labels:?}");
    }

    #[test]
    fn stdlib_module_dot_access_partial() {
        let src = "import std.math\nmath.f";
        let (program, cr) = check_with_stdlib(src);
        let resp = completions_for_position(&program, src, src.len() as u32, cr.as_ref(), None);
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"floor"), "expected 'floor' in {labels:?}");
        assert!(!labels.contains(&"abs"), "should not contain 'abs'");
    }

    #[test]
    fn stdlib_module_aliased_dot_access() {
        let src = "import std.math as m\nm.";
        let (program, cr) = check_with_stdlib(src);
        let resp = completions_for_position(&program, src, src.len() as u32, cr.as_ref(), None);
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"abs"), "expected 'abs' in {labels:?}");
        assert!(labels.contains(&"pow"), "expected 'pow' in {labels:?}");
    }

    #[test]
    fn stdlib_module_name_in_scope() {
        let src = "import std.math as math\nmath";
        let (program, cr) = check_with_stdlib(src);
        let resp = completions_for_position(&program, src, src.len() as u32, cr.as_ref(), None);
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"math"), "expected 'math' in {labels:?}");
    }

    // ── Directory collections ([collect.*]) ──────────────────────────

    fn collection_project(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("zz_lsp_collection_{tag}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("commands")).unwrap();
        std::fs::write(
            dir.join("zz.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\
             [collect.commands]\ndir = \"commands\"\nsig = \"func([str]) -> int\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("commands/greet.zz"),
            "pub func run(args: [str]) -> int { return 0 }\n",
        )
        .unwrap();
        dir
    }

    fn collection_env(root: &std::path::Path) -> CompletionEnv {
        CompletionEnv {
            doc_dir: Some(root.join("src")),
            seed_bindings: HashMap::new(),
        }
    }

    #[test]
    fn collection_import_path_completion() {
        let root = collection_project("import");
        let env = collection_env(&root);
        let src = "import collect.";
        let program = parse(src).program;
        let resp = completions_for_position(&program, src, src.len() as u32, None, Some(&env));
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"collect.commands"),
            "expected collection module in {labels:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_root_in_empty_import_completion() {
        let root = collection_project("import_root");
        let env = collection_env(&root);
        let src = "import ";
        let program = parse(src).program;
        let resp = completions_for_position(&program, src, src.len() as u32, None, Some(&env));
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        assert!(items.iter().any(|i| i.label == "collect"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_get_string_completion() {
        let root = collection_project("get");
        let env = collection_env(&root);
        let src = "import collect.commands\ncommands.get(\"gr";
        let program = parse(src).program;
        let resp = completions_for_position(&program, src, src.len() as u32, None, Some(&env));
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["greet"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn collection_namespace_dot_completion() {
        let root = collection_project("dot");
        let env = collection_env(&root);
        let src = "import collect.commands\ncommands.";
        let program = parse(src).program;
        let resp = completions_for_position(&program, src, src.len() as u32, None, Some(&env));
        let items = match resp {
            Some(CompletionResponse::Array(v)) => v,
            _ => panic!("expected array response"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"get"), "{labels:?}");
        assert!(labels.contains(&"all"), "{labels:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod audit_tests {
    //! Full completion audit: every documented trigger must serve.
    //! Each case resolves through `completions_for_position` (the exact
    //! function the `textDocument/completion` handler calls).
    use super::*;
    use zz_checker::check_program;
    use zz_frontend::parse;

    fn test_state() -> crate::state::GlobalState {
        crate::state::GlobalState::new()
    }

    /// Seeded check like the live recheck pipeline (imports applied).
    fn seeded(source: &str) -> (Program, Option<CheckResult>) {
        let state = test_state();
        let parsed = parse(source);
        let (ib, ifunc, is, ia, ie) = state.checker_seed_for(&parsed.program);
        let cr = check_program(&parsed.program, ib.clone(), ifunc, is, ia, ie, &[]);
        (parsed.program, Some(cr))
    }

    fn labels(resp: Option<CompletionResponse>) -> Vec<String> {
        match resp.expect("completion must return Some") {
            CompletionResponse::Array(v) => v.into_iter().map(|i| i.label).collect(),
            CompletionResponse::List(_) => panic!("expected array"),
        }
    }

    fn items_at(src: &str) -> Vec<CompletionItem> {
        let (program, cr) = seeded(src);
        let offset = src.len() as u32;
        match completions_for_position(&program, src, offset, cr.as_ref(), None).expect("some") {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        }
    }

    // ── 1. scope ──────────────────────────────────────────────────────
    #[test]
    fn audit_scope_keywords() {
        let src = "x := 1\nret";
        let (p, cr) = seeded(src);
        let l = labels(completions_for_position(
            &p,
            src,
            src.len() as u32,
            cr.as_ref(),
            None,
        ));
        assert!(l.contains(&"return".to_string()), "keywords serve: {l:?}");
    }

    #[test]
    fn audit_scope_locals() {
        let src = "myvar := 1\nmyv";
        let (p, cr) = seeded(src);
        let l = labels(completions_for_position(
            &p,
            src,
            src.len() as u32,
            cr.as_ref(),
            None,
        ));
        assert!(l.contains(&"myvar".to_string()), "locals serve: {l:?}");
    }

    #[test]
    fn audit_scope_std_root() {
        let src = "import std.math\ns";
        let l: Vec<String> = items_at(src).into_iter().map(|i| i.label).collect();
        assert!(l.contains(&"std".to_string()), "`std` discoverable: {l:?}");
    }

    #[test]
    fn audit_scope_import_ns() {
        let src = "import std.math\nm";
        let l: Vec<String> = items_at(src).into_iter().map(|i| i.label).collect();
        assert!(l.contains(&"math".to_string()), "import ns serves: {l:?}");
    }

    // ── 2. dot access ─────────────────────────────────────────────────
    #[test]
    fn audit_dot_std_modules() {
        let l: Vec<String> = items_at("x := std.").into_iter().map(|i| i.label).collect();
        for m in ["math", "str", "vec", "json", "http", "fs"] {
            assert!(l.contains(&m.to_string()), "std. lists {m}: {l:?}");
        }
    }

    #[test]
    fn audit_dot_std_partial() {
        let l: Vec<String> = items_at("x := std.ma")
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(l.contains(&"math".to_string()), "std.ma filters: {l:?}");
        assert!(
            !l.contains(&"str".to_string()),
            "std.ma excludes str: {l:?}"
        );
    }

    #[test]
    fn audit_dot_math_members() {
        let src = "import std.math\nx := math.";
        let all: Vec<CompletionItem> = items_at(src);
        let l: Vec<&str> = all.iter().map(|i| i.label.as_str()).collect();
        assert!(
            l.contains(&"abs") && l.contains(&"sin"),
            "math. members: {l:?}"
        );
        assert!(all
            .iter()
            .all(|i| i.kind == Some(CompletionItemKind::FUNCTION)));
        assert!(all
            .iter()
            .all(|i| i.detail.as_deref().is_some_and(|d| d.starts_with("math."))));
    }

    #[test]
    fn audit_dot_math_partial() {
        let src = "import std.math\nx := math.s";
        let l: Vec<String> = items_at(src).into_iter().map(|i| i.label).collect();
        assert!(l.contains(&"sin".to_string()), "math.s filters: {l:?}");
        assert!(
            !l.contains(&"abs".to_string()),
            "math.s excludes abs: {l:?}"
        );
    }

    #[test]
    fn audit_dot_aliased_ns() {
        let src = "import std.math as m\nx := m.";
        let l: Vec<String> = items_at(src).into_iter().map(|i| i.label).collect();
        assert!(l.contains(&"abs".to_string()), "aliased ns serves: {l:?}");
    }

    #[test]
    fn audit_dot_struct_fields() {
        let src = "struct P { x: int, y: int }\np := P{ x: 1, y: 2 }\nv := p.";
        let l: Vec<String> = items_at(src).into_iter().map(|i| i.label).collect();
        assert!(
            l.contains(&"x".to_string()) && l.contains(&"y".to_string()),
            "fields: {l:?}"
        );
    }

    // ── 3. import paths ───────────────────────────────────────────────
    #[test]
    fn audit_import_bare_offers_std() {
        let l: Vec<String> = items_at("import ").into_iter().map(|i| i.label).collect();
        assert!(
            l.contains(&"std".to_string()),
            "`import ` offers std: {l:?}"
        );
    }

    #[test]
    fn audit_import_std_dot_lists_modules() {
        let l: Vec<String> = items_at("import std.")
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(l.contains(&"std.math".to_string()), "modules: {l:?}");
        assert!(
            l.contains(&"std.sqlz.postgres".to_string()),
            "nested: {l:?}"
        );
    }

    #[test]
    fn audit_import_partial_path() {
        let all = items_at("import std.ma");
        let l: Vec<&str> = all.iter().map(|i| i.label.as_str()).collect();
        assert!(l.contains(&"std.math"), "partial path: {l:?}");
        assert!(!l.iter().any(|s| s.starts_with("std.st")), "no str: {l:?}");
        // textEdit must replace the whole typed path (no std.std.math).
        let item = all.iter().find(|i| i.label == "std.math").unwrap();
        assert!(item.text_edit.is_some(), "import items carry textEdit");
    }

    #[test]
    fn audit_import_nested_partial() {
        let l: Vec<String> = items_at("import std.sqlz.post")
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(
            l.contains(&"std.sqlz.postgres".to_string()),
            "nested partial: {l:?}"
        );
    }

    #[test]
    fn audit_import_local_not_hijacked() {
        // `import foo` is a local module: scope context, not import-path.
        let src = "import foo";
        let ctx = detect_context(src, src.len() as u32, None).expect("some ctx");
        assert!(
            matches!(ctx, CompletionContext::Scope { .. }),
            "local import stays scope: {ctx:?}"
        );
    }

    // ── 4. selective lists ────────────────────────────────────────────
    #[test]
    fn audit_selective_open_paren() {
        let l: Vec<String> = items_at("import std.math(")
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(l.contains(&"PI".to_string()), "consts: {l:?}");
        assert!(l.contains(&"abs".to_string()), "fns: {l:?}");
    }

    #[test]
    fn audit_selective_partial() {
        let l: Vec<String> = items_at("import std.math(P")
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(l.contains(&"PI".to_string()), "PI: {l:?}");
        assert!(!l.contains(&"abs".to_string()), "excludes abs: {l:?}");
    }

    #[test]
    fn audit_selective_after_comma() {
        let l: Vec<String> = items_at("import std.math(PI, s")
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(l.contains(&"sin".to_string()), "after comma: {l:?}");
    }

    #[test]
    fn audit_selective_fs() {
        let l: Vec<String> = items_at("import std.fs(read_")
            .into_iter()
            .map(|i| i.label)
            .collect();
        assert!(l.contains(&"read_dir".to_string()), "fs members: {l:?}");
    }

    #[test]
    fn audit_selective_closed_not_context() {
        // Cursor past `)` is ordinary scope again.
        let src = "import std.math(PI)\nx := 1";
        let off = "import std.math(PI)".len() as u32;
        let ctx = detect_context(src, off, None).expect("some ctx");
        assert!(
            !matches!(ctx, CompletionContext::ImportSelective { .. }),
            "closed list is not selective: {ctx:?}"
        );
    }

    // ── 5. negatives ──────────────────────────────────────────────────
    #[test]
    fn audit_inside_string_no_completion() {
        let src = "x := \"math.\"";
        let ctx = detect_context(src, (src.len() - 1) as u32, None);
        assert!(ctx.is_none(), "string literal serves nothing: {ctx:?}");
    }
}

#[cfg(test)]
mod workspace_audit_tests {
    //! Workspace audit: the user's exact layout —
    //! `main.zz` + `math_utils/lib.zz` with `pub` items, plus a vendored
    //! registry-style dep. Diagnostics, member completion, selective
    //! lists and import paths must all agree with `zz check`.
    use super::*;
    use zz_checker::check_program;
    use zz_frontend::parse;

    fn write(path: &std::path::Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    const LIB_SRC: &str = "pub pi := 3.14159\npub e := 2.71828\npub func circle(r: float) -> float {\n    return pi * r * r\n}\npub func twice<T: Num>(x: T) -> T {\n    return x * x\n}\npub struct Point {\n    x: float,\n    y: float,\n}\n";

    /// Build <tmp>/proj with main_full.zz, main_sel.zz, math_utils/lib.zz.
    fn ws_project(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("zz-lsp-ws-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write(&root.join("math_utils/lib.zz"), LIB_SRC);
        write(
            &root.join("main_full.zz"),
            "import math_utils.lib\nfunc main() {\n    println(lib.circle(1.0))\n    println(lib.pi)\n    p := lib.Point{ x: 1.0, y: 2.0 }\n    println(p.x)\n    println(p.y)\n}\n",
        );
        write(
            &root.join("main_sel.zz"),
            "import math_utils.lib(pi, e)\nfunc main() {\n    println(pi)\n    println(e)\n    p := lib.Point{ x: 1.0, y: 2.0 }\n    println(p.x)\n    println(p.y)\n}\n",
        );
        root
    }

    fn ws_state() -> crate::state::GlobalState {
        crate::state::GlobalState::new()
    }

    fn ws_errors(state: &crate::state::GlobalState, file: &std::path::Path) -> Vec<String> {
        let src = std::fs::read_to_string(file).unwrap();
        let parsed = parse(&src);
        let (ib, ifunc, is, ia, ie) = state.checker_seed_for_path(&parsed.program, Some(file));
        let cr = check_program(&parsed.program, ib.clone(), ifunc, is, ia, ie, &[]);
        cr.errors.into_iter().map(|e| e.message).collect()
    }

    fn ws_env(root: &std::path::Path) -> CompletionEnv {
        CompletionEnv {
            doc_dir: Some(root.to_path_buf()),
            seed_bindings: HashMap::new(),
        }
    }

    /// Check `src` as if it were `file` and return the program, result,
    /// and an env carrying the exact seed bindings the check saw.
    fn ws_check(
        state: &crate::state::GlobalState,
        file: &std::path::Path,
        src: &str,
    ) -> (Program, CheckResult, CompletionEnv) {
        let parsed = parse(src);
        let (ib, ifunc, is, ia, ie) = state.checker_seed_for_path(&parsed.program, Some(file));
        let cr = check_program(&parsed.program, ib.clone(), ifunc, is, ia, ie, &[]);
        let env = CompletionEnv {
            doc_dir: file.parent().map(|d| d.to_path_buf()),
            seed_bindings: ib,
        };
        (parsed.program, cr, env)
    }

    // ── diagnostics ───────────────────────────────────────────────────
    #[test]
    fn audit_ws_full_import_clean() {
        let root = ws_project("full");
        let state = ws_state();
        let messages = ws_errors(&state, &root.join("main_full.zz"));
        assert!(
            messages.is_empty(),
            "full workspace import clean: {messages:?}"
        );
    }

    #[test]
    fn audit_ws_selective_clean() {
        let root = ws_project("sel");
        let state = ws_state();
        let messages = ws_errors(&state, &root.join("main_sel.zz"));
        assert!(
            messages.is_empty(),
            "selective workspace import clean: {messages:?}"
        );
    }

    // ── member completion ─────────────────────────────────────────────
    #[test]
    fn audit_ws_dot_members_everything_pub() {
        let root = ws_project("dot");
        let state = ws_state();
        let file = root.join("main_full.zz");
        let src = std::fs::read_to_string(&file).unwrap();
        let probe = format!("{src}\nprobe := lib.");
        let (program, cr, cenv) = ws_check(&state, &file, &probe);
        let items = match completions_for_position(
            &program,
            &probe,
            probe.len() as u32,
            Some(&cr),
            Some(&cenv),
        )
        .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        let find = |l: &str| items.iter().find(|i| i.label == l);
        assert_eq!(
            find("circle").and_then(|i| i.kind),
            Some(CompletionItemKind::FUNCTION),
            "funcs serve"
        );
        assert_eq!(
            find("pi").and_then(|i| i.kind),
            Some(CompletionItemKind::VARIABLE),
            "globals serve"
        );
        assert_eq!(
            find("Point").and_then(|i| i.kind),
            Some(CompletionItemKind::STRUCT),
            "structs serve"
        );
    }

    // ── installed-package import completion ──────────────────────────
    /// Project root with `zz.toml` declaring a path dep (`mid`) and a
    /// registry dep (`rand`), `src/main.zz` importing nothing. With
    /// `locked`, `zz.lock` pins `rand` at 0.4.1 (written through the
    /// lock API so the checksum verifies).
    fn dep_project(tag: &str, locked: bool) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("zz-lsp-dep-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("zz.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nmid = { path = \"../mid\" }\nrand = \"^0.4.1\"\n",
        )
        .unwrap();
        std::fs::write(root.join("src/main.zz"), "func main() {\n}\n").unwrap();
        if locked {
            let manifest =
                zz_pm::manifest::Manifest::load(&root.join("zz.toml")).expect("manifest");
            let mut lock = zz_pm::lock::Lockfile::new();
            lock.upsert(zz_pm::lock::LockedDep {
                name: "rand".to_string(),
                version: "0.4.1".to_string(),
                source: "registry+https://example.com/rand#0.4.1".to_string(),
                hash: "abc123".to_string(),
                commit: None,
                native: None,
            });
            lock.set_manifest_deps_hash(manifest.deps_hash());
            lock.save(&root.join("zz.lock")).expect("lock");
        }
        root
    }

    fn import_labels(root: &std::path::Path, src: &str) -> Vec<(String, String)> {
        let parsed = parse(src);
        let cenv = CompletionEnv {
            doc_dir: Some(root.join("src")),
            seed_bindings: HashMap::new(),
        };
        match completions_for_position(&parsed.program, src, src.len() as u32, None, Some(&cenv))
            .expect("some")
        {
            CompletionResponse::Array(v) => v
                .into_iter()
                .map(|i| (i.label, i.detail.unwrap_or_default()))
                .collect(),
            CompletionResponse::List(_) => panic!("expected array"),
        }
    }

    #[test]
    fn dep_names_offered_on_empty_prefix() {
        let root = dep_project("empty", true);
        let labels = import_labels(&root, "import ");
        assert!(
            labels.iter().any(|(l, d)| l == "mid" && d.contains("path")),
            "path dep offered: {labels:?}"
        );
        assert!(
            labels
                .iter()
                .any(|(l, d)| l == "rand" && d.contains("0.4.1")),
            "locked version shown: {labels:?}"
        );
        assert!(labels.iter().any(|(l, _)| l == "std"), "std root kept");
    }

    #[test]
    fn dep_names_filtered_by_prefix() {
        let root = dep_project("prefix", true);
        let labels = import_labels(&root, "import mi");
        assert!(
            labels.iter().any(|(l, _)| l == "mid"),
            "prefix match: {labels:?}"
        );
        assert!(
            labels.iter().all(|(l, _)| l != "rand"),
            "non-match excluded: {labels:?}"
        );
    }

    #[test]
    fn dep_names_degrade_without_lock() {
        // No zz.lock: the requirement string stands in for the version.
        let root = dep_project("unlocked", false);
        let labels = import_labels(&root, "import ");
        assert!(
            labels
                .iter()
                .any(|(l, d)| l == "rand" && d.contains("^0.4.1")),
            "req shown unlocked: {labels:?}"
        );
    }

    #[test]
    fn dep_names_absent_without_project() {
        let root = std::env::temp_dir().join(format!("zz-lsp-nodep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let labels = import_labels(&root, "import ");
        assert!(
            labels.iter().all(|(l, _)| l != "mid" && l != "rand"),
            "no project, no deps: {labels:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dep_name_dedupes_local_module() {
        // A local `mid.zz` and a `mid` dependency share the label: one
        // item, local wins.
        let root = dep_project("dedupe", true);
        std::fs::write(
            root.join("src/mid.zz"),
            "pub func x() -> int { return 1 }\n",
        )
        .unwrap();
        let labels = import_labels(&root, "import mi");
        let count = labels.iter().filter(|(l, _)| l == "mid").count();
        assert_eq!(count, 1, "single mid label: {labels:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── installed-package member completion ──────────────────────────
    /// Project root with a vendored `tiny` package (mirrors the deps.rs
    /// harvest fixture): `tiny.shout` must complete after `tiny.`.
    fn dep_member_project(tag: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("zz-lsp-depcomp-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("vendor/tiny/src")).unwrap();
        std::fs::write(
            root.join("zz.toml"),
            "[package]\nname = \"proj\"\nversion = \"0.1.0\"\n\n[dependencies]\ntiny = \"^0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("vendor/tiny/zz.toml"),
            "[package]\nname = \"tiny\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("vendor/tiny/src/tiny.zz"),
            "pub func shout(name: str) -> str {\n    return \"Hey {name}!\"\n}\n",
        )
        .unwrap();
        root
    }

    #[test]
    fn dep_member_completion_serves_harvested_ns() {
        let root = dep_member_project("member");
        let state = ws_state();
        let file = root.join("src/main.zz");
        let src = "import tiny\nfunc main() {\n    println(tiny.shout(\"a\"))\n}\n";
        let probe = format!("{src}\nprobe := tiny.");
        let (program, cr, cenv) = ws_check(&state, &file, &probe);
        assert!(
            cr.funcs.contains_key("tiny.shout"),
            "dep seed merged into check"
        );
        let items = match completions_for_position(
            &program,
            &probe,
            probe.len() as u32,
            Some(&cr),
            Some(&cenv),
        )
        .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        assert!(
            items.iter().any(|i| i.label == "shout"),
            "dep member serves: {:?}",
            items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    // ── ranking ──────────────────────────────────────────────────────
    fn ranked_labels(src: &str) -> Vec<(String, Option<String>)> {
        let parsed = parse(src);
        let cenv = CompletionEnv::default();
        match completions_for_position(&parsed.program, src, src.len() as u32, None, Some(&cenv))
            .expect("some")
        {
            CompletionResponse::Array(v) => v.into_iter().map(|i| (i.label, i.sort_text)).collect(),
            CompletionResponse::List(_) => panic!("expected array"),
        }
    }

    #[test]
    fn locals_rank_before_keywords() {
        let labels = ranked_labels("func main() {\n    retries := 3\n    ret");
        let pos = |l: &str| labels.iter().position(|(x, _)| x == l).expect(l);
        assert!(
            pos("retries") < pos("return"),
            "local beats keyword: {labels:?}"
        );
    }

    #[test]
    fn frequency_boosts_within_tier() {
        let src = "func main() {\n    alpha := 1\n    alpine := 2\n    x := alpha + alpha + alpha\n    al";
        let labels = ranked_labels(src);
        let pos = |l: &str| labels.iter().position(|(x, _)| x == l).expect(l);
        assert!(
            pos("alpha") < pos("alpine"),
            "used name floats up: {labels:?}"
        );
    }

    #[test]
    fn every_item_carries_ordered_sort_text() {
        let labels = ranked_labels("func main() {\n    x := 1\n    ");
        assert!(!labels.is_empty());
        let texts: Vec<&str> = labels
            .iter()
            .map(|(_, s)| s.as_deref().expect("sort_text set"))
            .collect();
        let mut sorted = texts.clone();
        sorted.sort();
        assert_eq!(texts, sorted, "vec order matches sortText");
    }

    #[test]
    fn imported_namespace_ranks_above_keyword() {
        let labels = ranked_labels("import math\nfunc main() {\n    ma");
        let pos = |l: &str| labels.iter().position(|(x, _)| x == l).expect(l);
        assert!(
            pos("math") < pos("match"),
            "imported ns beats keyword: {labels:?}"
        );
    }

    // ── selective lists ───────────────────────────────────────────────
    #[test]
    fn audit_ws_selective_list() {
        let root = ws_project("sellist");
        let state = ws_state();
        let file = root.join("main_sel.zz");
        // Simulate typing: file on disk is complete, but completion runs
        // on the buffer text with a partial selective list.
        let src = "import math_utils.lib(p\nfunc main() {\n    println(pi)\n}\n";
        let (program, cr, cenv) = ws_check(&state, &file, src);
        // Cursor sits right after the partial `p`, not at end of buffer.
        let offset = "import math_utils.lib(p".len() as u32;
        let items = match completions_for_position(&program, src, offset, Some(&cr), Some(&cenv))
            .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"pi"),
            "selective ws list serves pi: {labels:?}"
        );
        assert!(!labels.contains(&"circle"), "filters by prefix: {labels:?}");
    }

    // ── import paths ──────────────────────────────────────────────────
    #[test]
    fn audit_ws_import_path_lists_lib() {
        let root = ws_project("path");
        let src = "import math_utils.";
        let parsed = parse(src);
        let cenv = ws_env(&root);
        let items = match completions_for_position(
            &parsed.program,
            src,
            src.len() as u32,
            None,
            Some(&cenv),
        )
        .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"math_utils.lib"),
            "path lists lib: {labels:?}"
        );
    }

    #[test]
    fn audit_ws_import_bare_discovers_nested() {
        let root = ws_project("nested");
        let src = "import math_utils";
        let parsed = parse(src);
        let cenv = ws_env(&root);
        let items = match completions_for_position(
            &parsed.program,
            src,
            src.len() as u32,
            None,
            Some(&cenv),
        )
        .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"math_utils.lib"),
            "bare discovers nested: {labels:?}"
        );
    }

    #[test]
    fn audit_ws_import_empty_offers_std_and_local() {
        let root = ws_project("empty");
        let src = "import ";
        let parsed = parse(src);
        let cenv = ws_env(&root);
        let items = match completions_for_position(
            &parsed.program,
            src,
            src.len() as u32,
            None,
            Some(&cenv),
        )
        .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"std"), "empty offers std: {labels:?}");
        assert!(
            labels.iter().any(|l| !l.ends_with(".zz") && *l != "std"),
            "empty offers locals: {labels:?}"
        );
    }

    // ── generics (selective skips bare seeding by design) ───────────────
    #[test]
    fn audit_ws_selective_list_midtyping_generic() {
        // Buffer holds ONLY the half-typed import: the program offers no
        // import to seed from, so the typed path harvests on demand.
        let root = ws_project("genmid");
        let state = ws_state();
        let file = root.join("main_sel.zz");
        let src = "import math_utils.lib(tw";
        let (program, cr, _) = ws_check(&state, &file, src);
        let env = CompletionEnv {
            doc_dir: Some(root.clone()),
            seed_bindings: HashMap::new(),
        };
        let offset = src.len() as u32;
        let items = match completions_for_position(&program, src, offset, Some(&cr), Some(&env))
            .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"twice"),
            "generic mid-typing serves: {labels:?}"
        );
    }

    #[test]
    fn audit_ws_bare_scope_generic_selective() {
        // Complete import line; cursor on a bare call prefix in the body.
        let root = ws_project("genbare");
        let state = ws_state();
        let file = root.join("main_sel.zz");
        let src2 = "import math_utils.lib(twice)\nfunc main() {\n    y := tw";
        let (program, cr, env) = ws_check(&state, &file, src2);
        let offset = src2.len() as u32;
        let items = match completions_for_position(&program, src2, offset, Some(&cr), Some(&env))
            .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"twice"), "bare generic serves: {labels:?}");
    }

    #[test]
    fn audit_ws_dot_member_generic() {
        let root = ws_project("gendot");
        let state = ws_state();
        let file = root.join("main_full.zz");
        let src = std::fs::read_to_string(&file).unwrap();
        let probe = format!("{src}\nprobe := lib.tw");
        let (program, cr, env) = ws_check(&state, &file, &probe);
        let offset = probe.len() as u32;
        let items = match completions_for_position(&program, &probe, offset, Some(&cr), Some(&env))
            .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        assert!(
            items.iter().any(|i| i.label == "twice"),
            "dot generic serves"
        );
    }

    // ── vendored dep ──────────────────────────────────────────────────
    #[test]
    fn audit_dep_full_cycle() {
        // Registry-style dep via vendor/: diagnostics + members + selective.
        let root = std::env::temp_dir().join(format!("zz-lsp-depws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        write(&root.join("zz.toml"), "[package]\nname = \"proj\"\nversion = \"0.1.0\"\n\n[dependencies]\ntable2 = \"^0.1.0\"\n");
        write(
            &root.join("vendor/table2/zz.toml"),
            "[package]\nname = \"table2\"\nversion = \"0.1.0\"\n",
        );
        write(
            &root.join("vendor/table2/src/table2.zz"),
            "pub func render(rows: [[str]]) -> str {\n    return rows[0][0]\n}\n",
        );
        let main = root.join("main.zz");
        write(
            &main,
            "import table2\nfunc main() {\n    println(table2.render([[\"a\"]]))\n}\n",
        );
        let state = ws_state();
        let messages = ws_errors(&state, &main);
        assert!(messages.is_empty(), "dep import clean: {messages:?}");

        // member completion through the seeded check
        let src = std::fs::read_to_string(&main).unwrap();
        let probe = format!("{src}\nprobe := table2.");
        let (program, cr, cenv) = ws_check(&state, &main, &probe);
        let items = match completions_for_position(
            &program,
            &probe,
            probe.len() as u32,
            Some(&cr),
            Some(&cenv),
        )
        .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        assert!(
            items.iter().any(|i| i.label == "render"),
            "dep members serve"
        );
    }
}

#[cfg(test)]
mod paren_free_tests {
    //! No completion item may insert parens: what you see is what you get.
    //! (Stray `()` in editors comes from client autopairs hooks.)
    use super::*;
    use zz_checker::check_program;
    use zz_frontend::parse;

    fn all_items(src: &str, offset: u32) -> Vec<CompletionItem> {
        let parsed = parse(src);
        let state = crate::state::GlobalState::new();
        let (ib, ifunc, is, ia, ie) = state.checker_seed_for(&parsed.program);
        let cr = check_program(&parsed.program, ib.clone(), ifunc, is, ia, ie, &[]);
        let cenv = CompletionEnv::default();
        match completions_for_position(&parsed.program, src, offset, Some(&cr), Some(&cenv))
            .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        }
    }

    fn assert_bare(items: &[CompletionItem], ctx: &str) {
        for item in items {
            assert_eq!(
                item.insert_text_format,
                Some(tower_lsp::lsp_types::InsertTextFormat::PLAIN_TEXT),
                "{ctx}: {} must be plain text",
                item.label
            );
            let texts: Vec<&str> = [
                Some(item.label.as_str()),
                item.insert_text.as_deref(),
                item.filter_text.as_deref(),
            ]
            .into_iter()
            .flatten()
            .collect();
            for t in texts {
                assert!(
                    !t.contains('(') && !t.contains(')'),
                    "{ctx}: {} inserts parens via {t:?}",
                    item.label
                );
            }
            if let Some(tower_lsp::lsp_types::CompletionTextEdit::Edit(e)) = &item.text_edit {
                assert!(
                    !e.new_text.contains('(') && !e.new_text.contains(')'),
                    "{ctx}: {} inserts parens via textEdit {:?}",
                    item.label,
                    e.new_text
                );
            }
        }
        assert!(!items.is_empty(), "{ctx}: expected items to check");
    }

    #[test]
    fn scope_items_bare() {
        let src = "import std.math\nx := ma";
        assert_bare(&all_items(src, src.len() as u32), "scope");
    }

    #[test]
    fn member_items_bare() {
        let src = "import std.math\nx := math.s";
        assert_bare(&all_items(src, src.len() as u32), "member");
    }

    #[test]
    fn import_path_items_bare() {
        let src = "import std.ma";
        assert_bare(&all_items(src, src.len() as u32), "import-path");
    }

    #[test]
    fn selective_items_bare() {
        let src = "import std.math(s";
        assert_bare(&all_items(src, src.len() as u32), "selective");
    }

    #[test]
    fn snippet_triggers_unaffected() {
        // Snippet-source bodies legitimately contain parens (println("…"));
        // this only guards the LSP path, which must stay bare.
        let src = "import std.math\nprintln";
        let items = all_items(src, src.len() as u32);
        assert!(items.iter().any(|i| i.label == "println"));
    }
}

#[cfg(test)]
mod struct_literal_audit_tests {
    //! Struct literals: `User{na`, `User{id: 12, na`, `lib.Point{x`.
    use super::*;
    use zz_checker::check_program;
    use zz_frontend::parse;

    const STRUCT_SRC: &str = "struct User {\n    id: int,\n    name: str,\n    age: int,\n}\n";

    fn setup(src: &str) -> (Program, CheckResult, CompletionEnv) {
        let state = crate::state::GlobalState::new();
        let parsed = parse(src);
        let (ib, ifunc, is, ia, ie) = state.checker_seed_for(&parsed.program);
        let cr = check_program(&parsed.program, ib.clone(), ifunc, is, ia, ie, &[]);
        let env = CompletionEnv {
            doc_dir: None,
            seed_bindings: ib,
        };
        (parsed.program, cr, env)
    }

    fn complete_at(
        program: &Program,
        src: &str,
        offset: u32,
        cr: &CheckResult,
        env: &CompletionEnv,
    ) -> Vec<CompletionItem> {
        match completions_for_position(program, src, offset, Some(cr), Some(env)).expect("some") {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        }
    }

    #[test]
    fn audit_struct_literal_partial() {
        let src = format!("{STRUCT_SRC}u := User{{na");
        let (program, cr, env) = setup(&src);
        let items = complete_at(&program, &src, src.len() as u32, &cr, &env);
        assert_eq!(items.len(), 1, "only name matches: {items:?}");
        assert_eq!(items[0].label, "name");
        assert_eq!(items[0].kind, Some(CompletionItemKind::FIELD));
        assert!(items[0].detail.as_deref().unwrap().contains("str"));
    }

    #[test]
    fn audit_struct_literal_all_fields() {
        let src = format!("{STRUCT_SRC}u := User{{");
        let (program, cr, env) = setup(&src);
        let items = complete_at(&program, &src, src.len() as u32, &cr, &env);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"id") && labels.contains(&"name") && labels.contains(&"age"));
    }

    #[test]
    fn audit_struct_literal_after_comma() {
        let src = format!("{STRUCT_SRC}u := User{{id: 12, na");
        let (program, cr, env) = setup(&src);
        let items = complete_at(&program, &src, src.len() as u32, &cr, &env);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "name");
    }

    #[test]
    fn audit_struct_literal_value_position_falls_back() {
        // `User{name:` — past the field name: must not offer fields.
        let src = format!("{STRUCT_SRC}u := User{{name:");
        let (program, cr, env) = setup(&src);
        let items = complete_at(&program, &src, src.len() as u32, &cr, &env);
        assert!(!items
            .iter()
            .any(|i| i.kind == Some(CompletionItemKind::FIELD)));
    }

    #[test]
    fn audit_block_brace_falls_back_to_scope() {
        // Ordinary blocks keep scope completion (keywords survive).
        let src = "func main() {\n    x := 1\n    y := ";
        let (program, cr, env) = setup(src);
        let items = complete_at(&program, src, src.len() as u32, &cr, &env);
        assert!(
            items.iter().any(|i| i.label == "return"),
            "scope intact: {items:?}"
        );
    }

    #[test]
    fn audit_unknown_brace_name_falls_back() {
        // `if cond {` style: not a struct → scope, never empty.
        let src = "func main() {\n    if x {";
        let (program, cr, env) = setup(src);
        let items = complete_at(&program, src, src.len() as u32, &cr, &env);
        assert!(!items.is_empty());
    }
}

#[cfg(test)]
mod struct_literal_dep_tests {
    //! Dotted struct literals (`lib.Point{x`) resolve through the seed.
    use super::*;
    use zz_checker::check_program;
    use zz_frontend::parse;

    #[test]
    fn audit_struct_literal_dep_member() {
        let root = std::env::temp_dir().join(format!("zz-lsp-ws-depstruct-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lib = root.join("math_utils/lib.zz");
        std::fs::create_dir_all(lib.parent().unwrap()).unwrap();
        std::fs::write(
            &lib,
            "pub struct Point {\n    x: float,\n    y: float,\n}\n",
        )
        .unwrap();
        let main = root.join("main.zz");
        std::fs::write(&main, "import math_utils.lib\nfunc main() {\n}\n").unwrap();

        let state = crate::state::GlobalState::new();
        let src = "import math_utils.lib\nfunc main() {\n    p := lib.Point{";
        let parsed = parse(src);
        let (ib, ifunc, is, ia, ie) = state.checker_seed_for_path(&parsed.program, Some(&main));
        let cr = check_program(&parsed.program, ib.clone(), ifunc, is, ia, ie, &[]);
        assert!(
            cr.funcs.keys().any(|k| k == "lib.Point")
                || cr.structs.keys().any(|k| k == "lib.Point"),
            "seed carries lib.Point"
        );
        let env = CompletionEnv {
            doc_dir: Some(root.clone()),
            seed_bindings: ib,
        };
        let items = match completions_for_position(
            &parsed.program,
            src,
            src.len() as u32,
            Some(&cr),
            Some(&env),
        )
        .expect("some")
        {
            CompletionResponse::Array(v) => v,
            CompletionResponse::List(_) => panic!("expected array"),
        };
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(
            labels.contains(&"x") && labels.contains(&"y"),
            "dep struct fields serve: {labels:?}"
        );
        assert!(items
            .iter()
            .all(|i| i.kind == Some(CompletionItemKind::FIELD)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn scope_serves_keywords_builtins_and_types() {
        // Bare scope: missing lexer keywords (`pub`, `as`, `in`, …),
        // prelude builtins (`println`, `input`), primitives and bounds.
        let src = "func main() {\n    ";
        let parsed = zz_frontend::parse(src);
        let cenv = CompletionEnv::default();
        let items = match completions_for_position(
            &parsed.program,
            src,
            src.len() as u32,
            None,
            Some(&cenv),
        )
        .expect("some")
        {
            tower_lsp::lsp_types::CompletionResponse::Array(v) => v,
            tower_lsp::lsp_types::CompletionResponse::List(_) => panic!("expected array"),
        };
        let has = |l: &str| items.iter().any(|i| i.label == l);
        for kw in [
            "pub", "as", "in", "impl", "const", "extern", "mut", "enum", "type", "struct", "func",
            "return",
        ] {
            assert!(has(kw), "keyword serves: {kw}");
        }
        for ty in ["int", "float", "bool", "str"] {
            assert!(has(ty), "primitive serves: {ty}");
        }
        for b in ["Num", "Ord", "Eq", "Display"] {
            assert!(has(b), "bound serves: {b}");
        }
        let state = crate::state::GlobalState::new();
        let (ib, ifunc, is, ia, ie) = state.checker_seed_for(&parsed.program);
        let cr = zz_checker::check_program(&parsed.program, ib, ifunc, is, ia, ie, &[]);
        let items = match completions_for_position(
            &parsed.program,
            src,
            src.len() as u32,
            Some(&cr),
            Some(&cenv),
        )
        .expect("some")
        {
            tower_lsp::lsp_types::CompletionResponse::Array(v) => v,
            tower_lsp::lsp_types::CompletionResponse::List(_) => panic!("expected array"),
        };
        let has = |l: &str| items.iter().any(|i| i.label == l);
        for b in ["println", "print", "input", "len", "range"] {
            assert!(has(b), "builtin serves: {b}");
        }
    }

    #[test]
    fn scope_serves_enclosing_generic_params() {
        let src = "func min<T: Num>(a: T, b: T) -> T {\n    ";
        let parsed = zz_frontend::parse(src);
        let cenv = CompletionEnv::default();
        let items = match completions_for_position(
            &parsed.program,
            src,
            src.len() as u32,
            None,
            Some(&cenv),
        )
        .expect("some")
        {
            tower_lsp::lsp_types::CompletionResponse::Array(v) => v,
            tower_lsp::lsp_types::CompletionResponse::List(_) => panic!("expected array"),
        };
        assert!(
            items.iter().any(|i| i.label == "T"
                && i.kind == Some(tower_lsp::lsp_types::CompletionItemKind::TYPE_PARAMETER)),
            "generic param serves"
        );
        // Outside any function: no generic params leak in.
        let src2 = "x := ";
        let parsed2 = zz_frontend::parse(src2);
        let items2 = match completions_for_position(
            &parsed2.program,
            src2,
            src2.len() as u32,
            None,
            Some(&cenv),
        )
        .expect("some")
        {
            tower_lsp::lsp_types::CompletionResponse::Array(v) => v,
            tower_lsp::lsp_types::CompletionResponse::List(_) => panic!("expected array"),
        };
        assert!(
            items2
                .iter()
                .all(|i| i.kind != Some(tower_lsp::lsp_types::CompletionItemKind::TYPE_PARAMETER)),
            "no params at top level"
        );
    }
}
