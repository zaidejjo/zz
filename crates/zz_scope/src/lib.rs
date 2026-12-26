//! Scope management and variable lookup.

use zz_checker_core::{Checker, DefinedBinding};
use zz_diag_core::{DiagKind, FixIt, LintGroup, LintLevel, SecondaryLabel, Severity};
use zz_span_ast::span::Span;
use zz_structs::StructOps;
use zz_suggest::{common_prefix_len_ci, suggest_all, suggest_dotted, suggest_ranked, suggest_top3};
use zz_types::Type;

// Import suggestions and canonical resolution derive from the single
// `super::STD_MODULES` source (see `is_std_module_head`) — no parallel
// list to drift.

/// Extract the std module from a dotted name.
/// `math.sin` → `Some("math")`, `std.math.sin` → `Some("math")`,
/// `std.fs.read` → `Some("fs")`. Bare names or non-std names → `None`.
fn std_module_of(name: &str) -> Option<&str> {
    let dotted = name.strip_prefix("std.").unwrap_or(name);
    let head = dotted.split('.').next().unwrap_or("");
    if zz_checker_core::is_std_module_head(head) {
        Some(head)
    } else {
        None
    }
}

/// True when `module` is bound by a full or aliased import
/// (`import std.math`, `import std.math as m`, `import std.vec as v`).
fn is_std_module_imported(
    imports: &[(String, Span)],
    module_aliases: &std::collections::HashMap<String, String>,
    module: &str,
) -> bool {
    // Direct namespace binding (`import std.math` → imports has ("math", ...)).
    if imports.iter().any(|(alias, _)| alias == module) {
        return true;
    }
    // Module alias (`import std.math as m` → module_aliases has m → "std.math").
    if module_aliases
        .values()
        .any(|v| *v == format!("std.{module}"))
    {
        return true;
    }
    // Import alias of the module head (`import std.vec as v` → imports has
    // ("v", ...) and module_aliases has v → "std.vec").
    imports.iter().any(|(alias, _)| {
        module_aliases
            .get(alias)
            .is_some_and(|v| *v == format!("std.{module}"))
    })
}

pub trait ScopeOps {
    fn push_scope(&mut self);
    /// Strip the module prefix from a name for display.
    /// `"diag-typo.area"` → `"area"`, `"area"` → `"area"`.
    fn display_name(name: &str) -> &str;

    /// True when `name` spells a `std.math` numeric constant:
    /// `std.math.PI`, `math.PI` (via `import std.math`), or bare `PI`
    /// (via `import std.math(PI)` / `import std.math(*)`).
    ///
    /// Constants are true `Float` values, not zero-arg functions. Call sites
    /// additionally require the name to be present in `funcs` so import
    /// gating still applies (using `math.PI` without the import stays an
    /// "undefined variable" error).
    fn is_math_const(&self, name: &str) -> bool;

    fn pop_scope(&mut self);

    /// Emit `unused variable` warnings for one scope's recorded bindings,
    /// in the caller-provided (source) order. Bindings marked
    /// `warn_unused: false` (closure parameters) are skipped: their
    /// position comes from the callee's signature, so there is nothing
    /// the author could remove.
    fn emit_unused_binding_warnings(
        &mut self,
        scope_index: usize,
        entries: &[(String, DefinedBinding)],
    );

    fn define(&mut self, name: &str, ty: Type);

    fn define_at(&mut self, name: &str, ty: Type, span: Span);

    /// Define a binding, recording whether its unused-ness is worth
    /// warning about. Closure parameters pass `warn_unused: false`: the
    /// callee dictates the closure's arity, so a parameter cannot be
    /// removed and `_name` would only hide what the API signature says.
    fn define_binding_at(&mut self, name: &str, ty: Type, span: Span, warn_unused: bool);

    /// Define a variable, recording its immutability when `is_const`.
    fn define_var_at(&mut self, name: &str, ty: Type, span: Span, is_const: bool);

    /// Define an immutable (`const`) variable, remembering its declaration
    /// span so reassignment errors can point back at it.
    fn define_const_at(&mut self, name: &str, ty: Type, span: Span);

    /// If `name` resolves to a `const` binding, return its declaration span.
    /// Shadowing-aware: only the scope that actually binds the name is
    /// consulted, so an inner mutable shadow of an outer const is mutable.
    fn lookup_const_span(&mut self, name: &str) -> Option<Span>;

    /// Emit unused-variable warnings for the global scope (scope index 0).
    /// The global scope is never popped, so `pop_scope`'s check does not
    /// fire for top-level definitions. Also emits unused-import warnings.
    fn emit_global_unused_warnings(&mut self);

    fn lookup(&mut self, name: &str, span: Span) -> Type;

    /// Start observing `name` while its `:=` initializer is checked (#518).
    /// Returns the marker for [`Checker::finish_shadow_probes`].
    fn begin_shadow_probe(&mut self, name: String, span: Span) -> usize;

    /// Stop observing and return every probe whose initializer read the
    /// binding it shadows, outermost first.
    fn finish_shadow_probes(&mut self, mark: usize) -> Vec<zz_checker_core::ShadowProbe>;

    /// Like [`Checker::lookup`] but without the error: returns `None` when
    /// the name is not bound anywhere.
    fn lookup_opt(&mut self, name: &str) -> Option<Type>;

    /// Like [`lookup_opt`] but consults only local scope bindings (`env`),
    /// not the stdlib/function table (`funcs`). Used to decide whether a
    /// builtin such as `print`/`println` is shadowed by a local variable;
    /// a stdlib entry must not count as shadowing.
    fn local_lookup_opt(&mut self, name: &str) -> Option<Type>;

    /// Record a flow-sensitive narrowing of `name` to `ty` in the current
    /// scope (e.g. `if x is T` then-branch). Visible only until the scope
    /// is popped; `lookup_opt` consults it before the env binding.
    fn narrow(&mut self, name: String, ty: Type);

    /// Resolve a dotted path: first as a single qualified name (module
    /// bindings/functions), then as a struct-field walk from the first part.
    fn lookup_path(&mut self, parts: &[String], span: Span) -> Type;
}

impl ScopeOps for Checker {
    // --- environments -----------------------------------------------------

    fn push_scope(&mut self) {
        self.env.push(std::collections::HashMap::new());
        self.defined_names.push(std::collections::HashMap::new());
        self.const_env.push(std::collections::HashMap::new());
        self.names_at_depth.push(Vec::new());
        self.narrowing.push(std::collections::HashMap::new());
    }

    /// Strip the module prefix from a name for display.
    /// `"diag-typo.area"` → `"area"`, `"area"` → `"area"`.
    fn display_name(name: &str) -> &str {
        match name.rfind('.') {
            Some(pos) => &name[pos + 1..],
            None => name,
        }
    }

    /// True when `name` spells a `std.math` numeric constant:
    /// `std.math.PI`, `math.PI` (via `import std.math`), or bare `PI`
    /// (via `import std.math(PI)` / `import std.math(*)`).
    ///
    /// Constants are true `Float` values, not zero-arg functions. Call sites
    /// additionally require the name to be present in `funcs` so import
    /// gating still applies (using `math.PI` without the import stays an
    /// "undefined variable" error).
    fn is_math_const(&self, name: &str) -> bool {
        const LEAVES: &[&str] = &[
            "PI", "E", "TAU", "SQRT_2", "SQRT_1_2", "LN_2", "LN_10", "LOG10_E", "LOG2_E", "INF",
            "NAN",
        ];
        // Resolve selective-import aliases first (`pi` from
        // `import std.math(PI as pi)` checks as `math.PI`).
        let resolved = self
            .import_aliases
            .get(name)
            .map(|s| s.as_str())
            .unwrap_or(name);
        let (prefix, leaf) = match resolved.rsplit_once('.') {
            Some((p, l)) => (p, l),
            None => ("", resolved),
        };
        if !LEAVES.contains(&leaf) {
            return false;
        }
        if matches!(prefix, "" | "math" | "std.math") {
            return true;
        }
        // Resolve module-head aliases (`m.TAU` from `import std.math as m`).
        if let Some(module) = self.module_aliases.get(prefix) {
            return matches!(module.as_str(), "math" | "std.math");
        }
        false
    }

    fn pop_scope(&mut self) {
        // Warn about unused variables in this scope (skip the global scope).
        if let Some(defined) = self.defined_names.pop() {
            let scope_index = self.defined_names.len();
            // Evict the shadow-cache entries defined at this depth before
            // the env is popped. Shadowed outer values are restored lazily
            // by a linear re-walk on the next lookup, keeping correctness.
            if let Some(names) = self.names_at_depth.pop() {
                for name in names {
                    if self
                        .scope_cache
                        .get(&name)
                        .is_some_and(|(d, _)| *d == scope_index)
                    {
                        self.scope_cache.remove(&name);
                    }
                }
            }
            // Sort by (span, name): HashMap iteration order is
            // per-process random, and diagnostics must be byte-identical
            // across runs (the dual-engine parity harness diffs stderr
            // between two separate `zz` processes).
            let mut entries: Vec<(String, DefinedBinding)> = defined.into_iter().collect();
            entries.sort_by(|a, b| {
                (a.1.span.start, a.1.span.end, &a.0).cmp(&(b.1.span.start, b.1.span.end, &b.0))
            });
            self.emit_unused_binding_warnings(scope_index, &entries);
            // Reads of this scope's bindings can no longer be observed.
            self.used_bindings.retain(|(idx, _)| *idx != scope_index);
        }
        self.env.pop();
        self.const_env.pop();
        self.narrowing.pop();
    }

    /// Emit `unused variable` warnings for one scope's recorded bindings,
    /// in the caller-provided (source) order. Bindings marked
    /// `warn_unused: false` (closure parameters) are skipped: their
    /// position comes from the callee's signature, so there is nothing
    /// the author could remove.
    fn emit_unused_binding_warnings(
        &mut self,
        scope_index: usize,
        entries: &[(String, DefinedBinding)],
    ) {
        for (name, binding) in entries {
            if !binding.warn_unused {
                continue;
            }
            // Skip declarations whose initializer had a parse/lex error —
            // the declaration itself is already broken, no need to pile on
            // unused-variable warnings.
            if self.poisoned_decls.contains(name) {
                continue;
            }
            let display = Self::display_name(name);
            if !self.used_bindings.contains(&(scope_index, name.clone()))
                && !self.pub_names.contains(name)
                && !display.starts_with('_')
            {
                // Respect the `unused` lint group (`@lint(allow/deny = unused)`
                // and the CLI `--allow/--deny unused` base levels). Count
                // suppressed diagnostics so dead suppressions can be detected.
                if !self.levels.is_enabled(LintGroup::Unused) {
                    self.note_lint_suppressed(LintGroup::Unused);
                    continue;
                }
                let fixit_name = format!("_{display}");
                let mut diag = DiagKind::UnusedVar {
                    name: display.to_string(),
                    span: binding.span,
                    custom_message: Some(format!(
                        "unused variable `{display}` is never read, consider prefixing with `_{display}`"
                    )),
                }
                .into_raw();
                diag.span = Some(binding.span);
                diag = diag.with_secondary(SecondaryLabel {
                    span: binding.span,
                    message: "defined here".to_string(),
                });
                if self.levels.level_for(LintGroup::Unused) == LintLevel::Deny {
                    diag = diag.with_severity(Severity::Error);
                }
                diag = diag.with_fixit(FixIt::safe(binding.span, fixit_name, "rename to"));
                self.errors.push(diag);
            }
        }
    }

    fn define(&mut self, name: &str, ty: Type) {
        self.define_at(name, ty, Span::new(0, 0));
    }

    fn define_at(&mut self, name: &str, ty: Type, span: Span) {
        self.define_binding_at(name, ty, span, true);
    }

    /// Define a binding, recording whether its unused-ness is worth
    /// warning about. Closure parameters pass `warn_unused: false`: the
    /// callee dictates the closure's arity, so a parameter cannot be
    /// removed and `_name` would only hide what the API signature says.
    fn define_binding_at(&mut self, name: &str, ty: Type, span: Span, warn_unused: bool) {
        let depth = self.env.len().saturating_sub(1);
        self.env
            .last_mut()
            .unwrap()
            .insert(name.to_string(), ty.clone());
        // Record the definition span for unused-variable warnings.
        if let Some(scope) = self.defined_names.last_mut() {
            scope.insert(name.to_string(), DefinedBinding { span, warn_unused });
        }
        // O(1) shadow cache: innermost binding wins (defines happen at the
        // current depth, which is >= any cached depth for this name).
        self.scope_cache.insert(name.to_string(), (depth, ty));
        self.names_at_depth
            .last_mut()
            .unwrap()
            .push(name.to_string());
    }

    /// Define a variable, recording its immutability when `is_const`.
    fn define_var_at(&mut self, name: &str, ty: Type, span: Span, is_const: bool) {
        if is_const {
            self.define_const_at(name, ty, span);
        } else {
            self.define_at(name, ty, span);
        }
    }

    /// Define an immutable (`const`) variable, remembering its declaration
    /// span so reassignment errors can point back at it.
    fn define_const_at(&mut self, name: &str, ty: Type, span: Span) {
        self.define_at(name, ty, span);
        if let Some(scope) = self.const_env.last_mut() {
            scope.insert(name.to_string(), span);
        }
    }

    /// If `name` resolves to a `const` binding, return its declaration span.
    /// Shadowing-aware: only the scope that actually binds the name is
    /// consulted, so an inner mutable shadow of an outer const is mutable.
    fn lookup_const_span(&mut self, name: &str) -> Option<Span> {
        for (i, scope) in self.env.iter().enumerate().rev() {
            if scope.contains_key(name) {
                if let Some(s) = self.const_env[i].get(name) {
                    return Some(*s);
                }
                return None;
            }
        }
        None
    }

    /// Emit unused-variable warnings for the global scope (scope index 0).
    /// The global scope is never popped, so `pop_scope`'s check does not
    /// fire for top-level definitions. Also emits unused-import warnings.
    fn emit_global_unused_warnings(&mut self) {
        // --- Unused variables ---
        {
            // Snapshot defined names to avoid borrow issues, sorted by
            // (span, name): HashMap iteration order is per-process random
            // (see pop_scope).
            let mut entries: Vec<(String, DefinedBinding)> = self
                .defined_names
                .first()
                .map(|defined| {
                    defined
                        .iter()
                        .map(|(k, &v)| (k.clone(), v))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            entries.sort_by(|a, b| {
                (a.1.span.start, a.1.span.end, &a.0).cmp(&(b.1.span.start, b.1.span.end, &b.0))
            });
            self.emit_unused_binding_warnings(0, &entries);
        }

        // --- Unused imports ---
        let imports: Vec<(String, Span)> = self.imports.clone();
        for (alias, span) in &imports {
            // Skip imports we already suggested a member correction for:
            // the import *is* being used — just with a typo'd member — so
            // warning on it first buries the useful hint (Issue #1).
            if self.import_suggestion_hits.contains(alias) {
                continue;
            }
            let prefix = format!("{alias}.");
            let used = self
                .used_names
                .iter()
                .any(|n| n == alias || n.starts_with(&prefix))
                // Selective imports rewritten to canonical paths
                // (`join(...)` → `path.join(...)` by the loader): the
                // import is used when its qualified form was used. The
                // loader canonicalizes `std.*` calls to the `std.`-rooted
                // spelling (`pow(...)` → `std.math.pow(...)`), which never
                // matches the short alias form (`math.pow`) — so the
                // `std.`-rooted spelling counts too, or every selectively
                // imported std call warns falsely.
                || self.import_aliases.get(alias).is_some_and(|q| {
                    let qdot = format!("{q}.");
                    let stdq = format!("std.{q}");
                    let stdqdot = format!("{stdq}.");
                    self.used_names.iter().any(|n| {
                        n == q
                            || n.starts_with(&qdot)
                            || n == &stdq
                            || n.starts_with(&stdqdot)
                    })
                });
            if !used {
                // Respect the `style` lint group (`@lint(allow/deny = style)`
                // and CLI `--allow/--deny style`). The `LevelSet` doc lists
                // "import hygiene" under Style, so unused imports are
                // suppressed when Style is Allow. Count suppressed
                // diagnostics so dead suppressions can be detected.
                if !self.levels.is_enabled(LintGroup::Style) {
                    self.note_lint_suppressed(LintGroup::Style);
                    continue;
                }
                let mut diag = DiagKind::UnusedImport {
                    path: alias.clone(),
                    span: *span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*span);
                diag = diag.with_note("remove this import or use it in the program");
                self.errors.push(diag);
            }
        }
    }
    fn lookup(&mut self, name: &str, span: Span) -> Type {
        match self.lookup_opt(name) {
            Some(t) => {
                self.used_names.insert(name.to_string());
                if self.local_consts.contains(name) {
                    self.used_const_names.insert(name.to_string());
                }
                // Phase 2: Emit deprecation warning if the resolved name has
                // a successor API.
                if let Some(meta) = zz_checker_core::meta_for(name) {
                    if let Some(replaced_by) = meta.replaced_by {
                        let display = zz_checker_core::canonical_std_name(name)
                            .unwrap_or_else(|| name.to_string());
                        let mut diag = DiagKind::DeprecatedApiUsage {
                            name: name.to_string(),
                            span,
                            custom_message: Some(format!("`{display}` is deprecated")),
                        }
                        .into_raw();
                        diag.span = Some(span);
                        diag = diag
                            .with_note(format!(
                                "`{display}` is deprecated; use `{replaced_by}` instead"
                            ))
                            .with_fixit(FixIt::safe(
                                span,
                                replaced_by.to_string(),
                                "replace with successor",
                            ));
                        self.errors.push(diag);
                    }
                }
                t
            }
            None => {
                // Stdlib lookup: bare names (builtins) are always available.
                // Dotted names (`math.sin`, `std.math.sin`) only resolve via
                // the `std.*` canonical seed when the module is imported.
                let std_lookup_ok = if name.contains('.') {
                    std_module_of(name).is_some_and(|m| {
                        is_std_module_imported(&self.imports, &self.module_aliases, m)
                    })
                } else {
                    true
                };
                if std_lookup_ok {
                    if let Some(sig) = zz_checker_core::lookup_std(&self.funcs, name) {
                        if !sig.generics.is_empty() {
                            let mut diag = DiagKind::TypeMismatch {
                                expected: "concrete function".into(),
                                found: format!("generic function `{name}`"),
                                context: None,
                                expected_span: None,
                                found_span: Some(span),
                                custom_message: Some(format!(
                                    "cannot use generic function `{name}` as a value; call it with arguments"
                                )),
                            }
                            .into_raw();
                            diag.span = Some(span);
                            self.errors.push(diag);
                            return Type::Error;
                        }
                    }
                }
                // Build candidate list for typo suggestions.
                // Tier 1: names in scope, current module, imported, structs.
                let mut tier1: Vec<&str> = Vec::new();
                for scope in self.env.iter().rev() {
                    for key in scope.keys() {
                        tier1.push(key);
                    }
                }
                for key in &self.local_funcs {
                    tier1.push(key);
                }
                for key in self.import_aliases.keys() {
                    tier1.push(key);
                }
                for key in self.module_aliases.keys() {
                    tier1.push(key);
                }
                for key in self.structs.keys() {
                    tier1.push(key);
                }
                // Also add bare-name versions for module-qualified candidates.
                let mut extras: Vec<String> = Vec::new();
                for c in &tier1 {
                    if let Some(bare) = c.rsplit('.').next() {
                        if bare != *c {
                            extras.push(bare.to_string());
                        }
                    }
                }
                for e in &extras {
                    tier1.push(e);
                }
                // Tier 2: stdlib bare function names, but only when they share
                // at least 2 leading characters with the lookup name. This
                // prevents unrelated stdlib names (e.g. `bg_256` for
                // `black_box`) while still suggesting genuine typos
                // (`printn` → `println` shares "print").
                let tier2: Vec<&str> = self
                    .funcs
                    .keys()
                    .map(|k| k.as_str())
                    .filter(|k| {
                        let bare = k.rsplit('.').next().unwrap_or(k);
                        bare.len() >= 2
                            && name.len() >= 2
                            && zz_suggest::common_prefix_len_ci(name, bare) >= 2
                    })
                    .collect();

                // Try tier 1 first; fall back to tier 2 only if nothing
                // matched locally (keeps suggestions relevant).
                let ranked = suggest_ranked(name, &tier1, None);
                let ranked = if ranked.is_empty() {
                    suggest_ranked(name, &tier2, None)
                } else {
                    ranked
                };
                // Confident matches share a leading character and are within
                // the max edit distance; cap at three for display.
                let top: Vec<&str> = ranked
                    .iter()
                    .filter(|s| common_prefix_len_ci(name, s.candidate) >= 1)
                    .take(3)
                    .map(|s| s.candidate)
                    .collect();
                // If `name` is an import-alias head (`import std.fs as f`),
                // it's a namespace not a value — don't report "undefined
                // variable". The qualified call `f.write()` is resolved
                // via alias resolution in check_call_direct_name.
                if self.import_aliases.contains_key(name) || self.module_aliases.contains_key(name)
                {
                    return Type::Error;
                }
                let mut diag = DiagKind::UndefinedVar {
                    name: name.to_string(),
                    span,
                    custom_message: Some(format!("undefined variable `{name}`")),
                }
                .into_raw();
                diag.span = Some(span);
                // Suggest up to 3 closest matches. One clear winner → a safe
                // fixit; several plausible → an ambiguous fixit with the
                // alternatives so the caller/LSP can offer a pick-list.
                // A missing hint is better than a misleading one.
                let desc = |cand: &str| -> String {
                    zz_checker_core::meta_for(cand)
                        .and_then(|m| m.description)
                        .unwrap_or("")
                        .to_string()
                };
                match top.len() {
                    0 => {}
                    1 => {
                        let desc = desc(top[0]);
                        let note = if desc.is_empty() {
                            format!("did you mean `{}`?", top[0])
                        } else {
                            format!("did you mean `{}`? — {desc}", top[0])
                        };
                        diag = diag.with_note(note).with_fixit(FixIt::safe(
                            span,
                            top[0].to_string(),
                            "replace variable",
                        ));
                    }
                    _ => {
                        let alternatives: Vec<String> = top.iter().map(|s| s.to_string()).collect();
                        let desc = desc(top[0]);
                        let note = if desc.is_empty() {
                            format!("did you mean `{}`?", top[0])
                        } else {
                            format!("did you mean `{}`? — {desc}", top[0])
                        };
                        let alt_list = alternatives.join("`, `");
                        diag = diag.with_note(format!("{note} (`{alt_list}`)")).with_fixit(
                            FixIt::ambiguous(
                                span,
                                top[0].to_string(),
                                "replace variable",
                                alternatives,
                            ),
                        );
                    }
                }

                // If the name looks like `module.func` and matches a known
                // stdlib pattern, suggest adding the import — but only when
                // the import is not already present (#710). When the module
                // is already imported, the problem is the member name, so
                // suggest the closest member instead.
                if let Some((module, func)) = name.split_once('.') {
                    let std_module = if zz_checker_core::is_std_module_head(module) {
                        Some(module.to_string())
                    } else {
                        // Generalized: any other std module present in the
                        // seed (`std.M.*` keys), not just the table above.
                        self.funcs
                            .keys()
                            .any(|k| k.starts_with(&format!("std.{module}.")))
                            .then(|| module.to_string())
                    };
                    if let Some(mod_name) = std_module {
                        // Suppress when the module namespace is already bound
                        // by an import (full or aliased). Selective imports
                        // bind member names, not the namespace, so they do
                        // not suppress here — `math.sin` with only
                        // `import std.math(sin)` still needs `math`.
                        let import_present = self
                            .imports
                            .iter()
                            .any(|(alias, _)| alias.as_str() == mod_name)
                            || self.module_aliases.contains_key(&mod_name);
                        if !import_present {
                            let import_stmt = format!("import std.{mod_name}");
                            diag = diag.with_note(format!(
                                "add `{import_stmt}` at the top of the file to use `{name}`"
                            ));
                            // Create an "add import" fixit that inserts at the top of the file.
                            // Span (0,0) marks it as an insert-at-top, not a replacement at the
                            // variable's location; the renderer must not draw it under carets.
                            diag = diag.with_fixit(FixIt::safe(
                                Span::new(0, 0),
                                format!("{import_stmt}\n"),
                                "add import",
                            ));
                        } else {
                            // Module is already imported: the problem is the
                            // member name. Suggest the closest member of the
                            // module (`fs.delete` → `fs.remove`).
                            //
                            // Record that this import had a member suggestion:
                            // the unused-import pass will then skip warning on
                            // it, since the import *is* being used — just with
                            // a typo'd member.
                            self.import_suggestion_hits.insert(mod_name.clone());
                            let prefix = format!("std.{mod_name}.");
                            let members: Vec<&str> = self
                                .funcs
                                .keys()
                                .chain(self.structs.keys())
                                .filter(|k| {
                                    k.starts_with(&prefix) && !k[prefix.len()..].contains('.')
                                })
                                .map(|k| k.strip_prefix(&prefix).unwrap())
                                .collect();
                            if let Some((suggestion, _dist)) = suggest_all(func, &members).first() {
                                let qualified = format!("std.{mod_name}.{suggestion}");
                                let desc = zz_checker_core::meta_for(&qualified)
                                    .and_then(|m| m.description)
                                    .unwrap_or("");
                                let note = if desc.is_empty() {
                                    format!(
                                        "`{mod_name}` is imported; did you mean `{mod_name}.{suggestion}`?"
                                    )
                                } else {
                                    format!(
                                        "`{mod_name}` is imported; did you mean `{mod_name}.{suggestion}`? — {desc}"
                                    )
                                };
                                diag = diag.with_note(note);
                            } else {
                                // Builtin hint: `test.fail` / `test.assert`
                                // used after `import std.test`, but these
                                // are bare builtins — suggest using them
                                // without import.
                                if self.funcs.contains_key(func) && !func.contains('.') {
                                    let note = format!(
                                        "`{func}` is not a member of `{mod_name}`. `{func}` is a built-in function — use it bare without importing: `{func}(...)`",
                                    );
                                    diag = diag.with_note(note).with_fixit(FixIt::safe(
                                        span,
                                        func.to_string(),
                                        "replace with builtin",
                                    ));
                                } else {
                                    diag = diag.with_note(format!(
                                        "`{mod_name}` is imported; `{member}` is not a member of `{mod_name}`",
                                        member = func
                                    ));
                                }
                            }
                        }
                    }
                } else {
                    // Bare name matching exactly one std export (`sin` →
                    // `std.math.sin`): point at the import that provides it.
                    // Capped at 3 modules; more than that is a common word,
                    // not a missed import.
                    let mut providers: Vec<String> = Vec::new();
                    for key in self.funcs.keys().chain(self.structs.keys()) {
                        if let Some(rest) = key.strip_prefix("std.") {
                            if let Some((module, bare)) = rest.split_once('.') {
                                if bare == name && !bare.contains('.') {
                                    let m = module.to_string();
                                    if !providers.contains(&m) {
                                        providers.push(m);
                                    }
                                }
                            }
                        }
                    }
                    providers.sort();
                    providers.truncate(3);
                    if !providers.is_empty() {
                        // Bare name → selective import is the primary fixit:
                        // the user wrote bare `sin`, so `import std.math(sin)`
                        // makes `sin` work exactly as typed. `import std.math`
                        // (full module) is the alternative: then you'd write
                        // `math.sin(...)`.
                        let full_imports = providers
                            .iter()
                            .map(|m| format!("`import std.{m}`"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        diag = diag.with_note(format!(
                            "to use `{name}`, add {full_imports} at the top of the file"
                        ));
                        // Attach the description of each provider's symbol so
                        // the user knows what the import gives them.
                        for m in &providers {
                            let qualified = format!("std.{m}.{name}");
                            if let Some(desc) =
                                zz_checker_core::meta_for(&qualified).and_then(|m| m.description)
                            {
                                diag = diag.with_note(format!(
                                    "`std.{m}.{name}` — {desc}",
                                    m = m,
                                    name = name
                                ));
                            }
                        }
                        if providers.len() == 1 {
                            let m = &providers[0];
                            // Primary fixit: selective import so bare `name` works as typed.
                            diag = diag.with_fixit(FixIt::safe(
                                Span::new(0, 0),
                                format!("import std.{m}({name})\n"),
                                "add selective import",
                            ));
                            // Secondary note: alternative full-module import.
                            diag = diag.with_note(format!(
                                "or `import std.{m}` and call `{m}.{name}(...)`",
                                m = m,
                                name = name
                            ));
                        }
                    }
                }
                self.errors.push(diag);
                self.had_undefined_var = true;
                Type::Error
            }
        }
    }

    /// Start observing `name` while its `:=` initializer is checked (#518).
    /// Returns the marker for [`Checker::finish_shadow_probes`].
    fn begin_shadow_probe(&mut self, name: String, span: Span) -> usize {
        let mark = self.shadow_probes.len();
        self.shadow_probes.push(zz_checker_core::ShadowProbe {
            name,
            span,
            depth: self.env.len().saturating_sub(1),
            referenced: false,
        });
        mark
    }

    /// Stop observing and return every probe whose initializer read the
    /// binding it shadows, outermost first.
    fn finish_shadow_probes(&mut self, mark: usize) -> Vec<zz_checker_core::ShadowProbe> {
        let mut out = Vec::new();
        while self.shadow_probes.len() > mark {
            let probe = self.shadow_probes.pop().expect("probe above the mark");
            if probe.referenced {
                out.push(probe);
            }
        }
        out
    }

    /// Like [`Checker::lookup`] but without the error: returns `None` when
    /// the name is not bound anywhere.
    fn lookup_opt(&mut self, name: &str) -> Option<Type> {
        let depth = self.env.len().saturating_sub(1);
        // Flow-sensitive narrowing: a refined type recorded for the current
        // scope (e.g. `if x is T` then-branch, match-arm binding) overrides
        // the env binding. Walk narrowing depths downward (inner first) like
        // the env walk so a narrowing set in an enclosing branch scope is
        // visible to nested blocks, and is discarded when that scope pops.
        for d in (0..=depth).rev() {
            if let Some(t) = self.narrowing.get(d).and_then(|m| m.get(name)) {
                self.used_names.insert(name.to_string());
                self.used_bindings.insert((d, name.to_string()));
                for probe in self.shadow_probes.iter_mut() {
                    if probe.name == name && d < depth {
                        probe.referenced = true;
                    }
                }
                return Some(t.clone());
            }
        }
        // O(1) shadow-cache lookup: innermost binding per name.
        if let Some((depth, ty)) = self.scope_cache.get(name).cloned() {
            self.used_names.insert(name.to_string());
            self.used_bindings.insert((depth, name.to_string()));
            for probe in self.shadow_probes.iter_mut() {
                if probe.name == name && depth < probe.depth {
                    probe.referenced = true;
                }
            }
            return Some(ty);
        }
        // Fallback: linear scope walk (repopulates the cache after a pop
        // evicted a shadowed outer binding).
        for (depth, scope) in self.env.iter().enumerate().rev() {
            if let Some(t) = scope.get(name) {
                let t = t.clone();
                self.used_names.insert(name.to_string());
                // Binding-level usage: an inner shadow must not keep an
                // outer same-named binding alive (and vice versa).
                self.used_bindings.insert((depth, name.to_string()));
                // #518: a read resolving to a *shallower* scope hit the
                // binding the declaration under check would shadow. Fields
                // are borrowed disjointly — `self.env` above is still live.
                for probe in self.shadow_probes.iter_mut() {
                    if probe.name == name && depth < probe.depth {
                        probe.referenced = true;
                    }
                }
                // Repopulate the cache so subsequent lookups are O(1).
                self.scope_cache
                    .insert(name.to_string(), (depth, t.clone()));
                return Some(t);
            }
        }
        //
        // Resolve import aliases: bare names (f → math.add via selective
        // import) and dotted heads (v.len → std.vec.len via full import).
        let alias_name = if name.contains('.') {
            name.split_once('.')
                .and_then(|(head, rest)| {
                    self.import_aliases
                        .get(head)
                        .map(|a| format!("{}.{}", a, rest))
                })
                .unwrap_or_else(|| name.to_string())
        } else {
            self.import_aliases
                .get(name)
                .cloned()
                .unwrap_or_else(|| name.to_string())
        };
        let std_name = if alias_name != name {
            &alias_name
        } else {
            name
        };

        // Whether the canonical std fallback (math.sin → std.math.sin) is
        // allowed: only when the module head is imported.
        let std_lookup_ok = if alias_name != name {
            true
        } else if std_name.contains('.') {
            std_module_of(std_name)
                .is_some_and(|m| is_std_module_imported(&self.imports, &self.module_aliases, m))
        } else {
            true
        };

        // Direct lookup for user-qualified names (app.math.add) — always works.
        if let Some(sig) = self.funcs.get(std_name) {
            self.used_names.insert(name.to_string());
            // Non-std namespaced generics can't be used as bare values, but
            // `std.*` namespaced generics (e.g. `std.vec.len`) are namespace
            // references and must return `Type::Named` so call sites like
            // `v.len([1])` resolve to `std.vec.len([1])` instead of treating
            // `v` as a receiver.
            if sig.generics.is_empty() || std_name.starts_with("std.") {
                // Math constants (`math.PI`, `std.math.PI`, bare `PI` via a
                // selective import) are true `Float` values, not function
                // values — `println(math.PI)` must not suggest `()`.
                if sig.params.is_empty()
                    && matches!(sig.ret, Type::Float)
                    && self.is_math_const(std_name)
                {
                    return Some(Type::Float);
                }
                // Function used as a value: give its (uninstantiated) type. Call
                // sites handle generic instantiation via the Named path below.
                return Some(Type::Named(std_name.to_string()));
            }
        }
        // Canonical std fallback only for imported modules (math.sin → std.math.sin).
        if std_lookup_ok {
            if let Some(canonical) = zz_checker_core::canonical_std_name(std_name) {
                if let Some(sig) = self.funcs.get(&canonical) {
                    self.used_names.insert(name.to_string());
                    if !sig.generics.is_empty() {
                        return None;
                    }
                    if sig.params.is_empty()
                        && matches!(sig.ret, Type::Float)
                        && self.is_math_const(&canonical)
                    {
                        return Some(Type::Float);
                    }
                    return Some(Type::Named(canonical));
                }
            }
            // Namespace alias: `v` → `std.vec` or `tkeys` → `tui.keys`. If
            // there are funcs members under this prefix, return the namespace
            // as a Named type so field access (`tkeys.up` → `tui.keys.up`)
            // works in lookup_path and check_call_field_callee.
            if alias_name != name
                && self
                    .funcs
                    .keys()
                    .any(|k| k.starts_with(&format!("{}.", std_name)))
            {
                return Some(Type::Named(std_name.to_string()));
            }
        }
        // not in env scopes. If a state name was not found in env (e.g. inside
        // an `atomic { }` block where env scopes are nested), fall back to
        // `state_names` with a fresh inference variable; the type will be
        // resolved by unification at the use site.
        if self.state_names.contains(name) {
            return Some(self.unifier.fresh_var());
        }
        // Also try the bare (last-segment) name for state bindings that were
        // registered before namespace rewriting.
        if let Some(bare) = name.rsplit('.').next() {
            if bare != name && self.state_names.contains(bare) {
                return Some(self.unifier.fresh_var());
            }
        }
        None
    }

    /// Consults only local scope bindings (`env`), not `funcs`.
    fn local_lookup_opt(&mut self, name: &str) -> Option<Type> {
        for (depth, scope) in self.env.iter().enumerate().rev() {
            if let Some(t) = scope.get(name) {
                let t = t.clone();
                self.used_names.insert(name.to_string());
                self.used_bindings.insert((depth, name.to_string()));
                for probe in self.shadow_probes.iter_mut() {
                    if probe.name == name && depth < probe.depth {
                        probe.referenced = true;
                    }
                }
                return Some(t);
            }
        }
        None
    }

    /// Record a flow-sensitive narrowing of `name` to `ty` in the current
    /// scope (e.g. `if x is T` then-branch). Visible only until the scope
    /// is popped; `lookup_opt` consults it before the env binding.
    fn narrow(&mut self, name: String, ty: Type) {
        let depth = self.env.len().saturating_sub(1);
        self.narrowing
            .get_mut(depth)
            .expect("narrowing map is kept parallel to env")
            .insert(name, ty);
    }

    /// Resolve a dotted path: first as a single qualified name (module
    /// bindings/functions), then as a struct-field walk from the first part.
    fn lookup_path(&mut self, parts: &[String], span: Span) -> Type {
        let joined = parts.join(".");
        if let Some(t) = self.lookup_opt(&joined) {
            // Phase 2: Emit deprecation warning if the resolved name has
            // a successor API.
            if let Some(meta) = zz_checker_core::meta_for(&joined) {
                if let Some(replaced_by) = meta.replaced_by {
                    let display = zz_checker_core::canonical_std_name(&joined)
                        .unwrap_or_else(|| joined.clone());
                    let mut diag = DiagKind::DeprecatedApiUsage {
                        name: joined.clone(),
                        span,
                        custom_message: Some(format!("`{display}` is deprecated")),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    diag = diag
                        .with_note(format!(
                            "`{display}` is deprecated; use `{replaced_by}` instead"
                        ))
                        .with_fixit(FixIt::safe(
                            span,
                            replaced_by.to_string(),
                            "replace with successor",
                        ));
                    self.errors.push(diag);
                }
            }
            return t;
        }
        // Import alias resolution for dotted paths: `v.len` → `std.vec.len`
        // when `v` is an import alias of `std.vec`.
        if parts.len() >= 2 {
            if let Some(alias_target) = self.import_aliases.get(&parts[0]) {
                let alias_joined = format!("{}.{}", alias_target, parts[1..].join("."));
                if let Some(t) = self.lookup_opt(&alias_joined) {
                    return t;
                }
            }
        }
        let Some(root) = self.lookup_opt(&parts[0]) else {
            // Suggest typo corrections for the root name.
            let mut candidates: Vec<&str> = Vec::new();
            for scope in self.env.iter().rev() {
                for key in scope.keys() {
                    candidates.push(key);
                }
            }
            for key in self.funcs.keys() {
                candidates.push(key);
            }
            for key in self.structs.keys() {
                candidates.push(key);
            }
            // A lone namespace head (`env` in `env.tmp_dir(...)`) is a
            // receiver probe, not a missing value: stay silent here and
            // let the caller's joined-name check report (with its typo
            // hint). Bare `env` as a value still errors via `lookup`.
            if parts.len() == 1 {
                let prefix = format!("{}.", parts[0]);
                if candidates.iter().any(|c| c.starts_with(&prefix)) {
                    return Type::Error;
                }
            }
            let mut diag = DiagKind::UndefinedVar {
                name: joined.clone(),
                span,
                custom_message: Some(format!("undefined variable `{joined}`")),
            }
            .into_raw();
            diag.span = Some(span);
            // Unimported-but-known std module root (`math.sin` without
            // `import std.math`): suggest the import alongside any typo
            // hint below. Reaching here means the root did not resolve,
            // so a known module name is necessarily unimported. Attached
            // before the typo branches because the dotted branch returns
            // early.
            if parts.len() >= 2 && zz_checker_core::is_std_module_head(&parts[0]) {
                let mod_name = &parts[0];
                // Suppress the import hint when the module is already
                // imported (#710): the real problem is the member name.
                let import_present = self.imports.iter().any(|(a, _)| a == mod_name)
                    || self.module_aliases.contains_key(mod_name);
                if import_present {
                    // Module is imported: point at the closest member
                    // (`fs.delete` → `fs.remove`).
                    let prefix = format!("std.{mod_name}.");
                    let members: Vec<&str> = self
                        .funcs
                        .keys()
                        .chain(self.structs.keys())
                        .filter(|k| k.starts_with(&prefix) && !k[prefix.len()..].contains('.'))
                        .map(|k| k.strip_prefix(&prefix).unwrap())
                        .collect();
                    if let Some(suggestion) = suggest_top3(&parts[1], &members).first() {
                        diag = diag.with_note(format!(
                            "`{mod_name}` is imported; did you mean `{mod_name}.{suggestion}`?"
                        ));
                        self.errors.push(diag);
                        self.had_undefined_var = true;
                        return Type::Error;
                    } else {
                        diag = diag.with_note(format!(
                            "`{mod_name}` is imported; `{member}` is not a member of `{mod_name}`",
                            member = parts[1]
                        ));
                    }
                } else {
                    let import_stmt = format!("import std.{mod_name}");
                    diag = diag.with_note(format!(
                        "add `{import_stmt}` at the top of the file to use `{joined}`"
                    ));
                    diag = diag.with_fixit(FixIt::safe(
                        Span::new(0, 0),
                        format!("{import_stmt}\n"),
                        "add import",
                    ));
                }
            }
            // Dotted paths (`env.tmp_dir`) match segment-wise first:
            // whole-string Levenshtein drowns a 1-char tail typo in the
            // shared prefix. Falls back to root-name suggestions.
            if parts.len() >= 2 {
                if let Some(dotted) = suggest_dotted(&joined, &candidates) {
                    diag = diag.with_note(format!("did you mean `{dotted}`?"));
                    diag =
                        diag.with_fixit(FixIt::safe(span, dotted.to_string(), "replace variable"));
                    self.errors.push(diag);
                    self.had_undefined_var = true;
                    return Type::Error;
                }
            }
            let confident = suggest_top3(&parts[0], &candidates);
            match confident.as_slice() {
                [] => {}
                [single] => {
                    diag = diag.with_note(format!("did you mean `{single}`?"));
                    let root_span = Span::new(span.start, span.start + parts[0].len() as u32);
                    diag = diag.with_fixit(FixIt::safe(
                        root_span,
                        single.to_string(),
                        "replace variable",
                    ));
                }
                multiple => {
                    let listed: Vec<String> = multiple.iter().map(|s| format!("`{s}`")).collect();
                    diag = diag.with_note(format!("did you mean {}?", listed.join(" or ")));
                    let root_span = Span::new(span.start, span.start + parts[0].len() as u32);
                    let alts: Vec<String> = multiple.iter().map(|s| s.to_string()).collect();
                    diag = diag.with_fixit(FixIt::ambiguous(
                        root_span,
                        multiple[0].to_string(),
                        "replace variable",
                        alts,
                    ));
                }
            }
            self.errors.push(diag);
            self.had_undefined_var = true;
            return Type::Error;
        };
        let mut ty = root;
        for field in &parts[1..] {
            match self.unifier.resolve(&ty) {
                Type::Struct(name, args) => {
                    // On failure the helper reports and yields `Unit`;
                    // paths stop here (historical: `Type::Error`) so a
                    // bad middle segment doesn't cascade per segment.
                    let before = self.errors.len();
                    ty = self.struct_field_access(&name, &args, field, span);
                    if self.errors.len() > before {
                        return Type::Error;
                    }
                }
                Type::Dict(k, v) => {
                    // Dict field access: req.body returns the value type
                    if let Err(e) = self.unifier.unify(&Type::Str, &k) {
                        self.report_mismatch(e, span);
                    }
                    ty = *v;
                }
                Type::HttpRequest => {
                    // Typed request field access: `req.method/path/body`
                    // are `str`; `req.headers/query/params` are `{str: str}`.
                    ty = match field.as_str() {
                        "method" | "path" | "body" => Type::Str,
                        "headers" | "query" | "params" => {
                            Type::Dict(Box::new(Type::Str), Box::new(Type::Str))
                        }
                        _ => {
                            let mut diag = DiagKind::HttpRequestNoField {
                                name: field.clone(),
                                span,
                                custom_message: None,
                            }
                            .into_raw();
                            diag.span = Some(span);
                            self.errors.push(diag);
                            return Type::Error;
                        }
                    };
                }
                Type::Var(_) => {
                    // Inference variable — not yet resolved (e.g. untyped closure param).
                    // Return a fresh var; unification will catch real mismatches later.
                    ty = self.unifier.fresh_var();
                }
                Type::Error => {
                    // Cascade root already reported: a field access on an
                    // `<error>` value must not spawn a new diagnostic
                    // (#711). Keep the error type so downstream accesses
                    // also stay silent.
                    ty = Type::Error;
                }
                Type::Named(ns) if ns.starts_with("std.") => {
                    // Namespace member access: `v.len` where `v` resolved
                    // to `Type::Named("std.vec")`. Look up `std.vec.len`
                    // in funcs.
                    let field_key = format!("{}.{}", ns, field);
                    if self.funcs.contains_key(&field_key) {
                        ty = Type::Named(field_key);
                    } else {
                        // Suggest the closest member with a description,
                        // e.g. `fs.remve` → `fs.remove` — "removes a file or
                        // empty directory".
                        let module = ns.strip_prefix("std.").unwrap_or(ns.as_str());
                        let prefix = format!("{ns}.");
                        let members: Vec<&str> = self
                            .funcs
                            .keys()
                            .chain(self.structs.keys())
                            .filter(|k| k.starts_with(&prefix) && !k[prefix.len()..].contains('.'))
                            .map(|k| k.strip_prefix(&prefix).unwrap())
                            .collect();
                        let mut diag = DiagKind::NoSuchMemberOnNamespace {
                            name: field.clone(),
                            span,
                            custom_message: Some(format!(
                                "no such member `{field}` on namespace `{ns}`"
                            )),
                        }
                        .into_raw();
                        diag.span = Some(span);
                        // Builtin hint: `test.fail` / `test.assert` used
                        // after `import std.test`, but these are bare
                        // builtins — suggest using them without import.
                        if field == "fail" || field == "assert" {
                            let note = format!(
                                "`{field}` is not a member of `{ns}`. `{field}` is a built-in function — use it bare without importing: `{field}(...)`",
                            );
                            diag = diag.with_note(note).with_fixit(FixIt::safe(
                                span,
                                field.to_string(),
                                "replace with builtin",
                            ));
                            self.errors.push(diag);
                            return Type::Error;
                        }
                        // Require a shared leading character (like suggest_top3)
                        // so a far/no-prefix candidate such as `math.INF` is
                        // never suggested for a typo like `math.remve`.
                        let suggestion = suggest_top3(field, &members).into_iter().next();
                        if let Some(suggestion) = suggestion {
                            let qualified = format!("{ns}.{suggestion}");
                            let desc = zz_checker_core::meta_for(&qualified)
                                .and_then(|m| m.description)
                                .unwrap_or("");
                            // Main note: the missing member.
                            diag = diag
                                .with_note(format!("no such member `{field}` on namespace `{ns}`"));
                            // Separate note: "did you mean" on its own line,
                            // using the unqualified spelling the user typed
                            // (`fs.remove`, not `std.fs.remove`).
                            let note = if desc.is_empty() {
                                format!("did you mean `{module}.{suggestion}`?")
                            } else {
                                format!("did you mean `{module}.{suggestion}`? — {desc}")
                            };
                            diag = diag.with_note(note);
                            // One confident suggestion → a safe fixit that
                            // replaces the misspelled member with the best match.
                            diag = diag.with_fixit(FixIt::safe(
                                span,
                                suggestion.to_string(),
                                "replace member name",
                            ));
                            // Record the hit so the unused-import pass skips
                            // this module — the import *is* being used.
                            self.import_suggestion_hits.insert(module.to_string());
                        }
                        self.errors.push(diag);
                        return Type::Error;
                    }
                }
                other => {
                    let mut diag = DiagKind::CannotAssignToFieldOfNonStruct {
                        field: field.clone(),
                        ty: format!("{other}"),
                        span,
                        custom_message: Some(format!(
                            "cannot access field `{field}` on a value of type `{other}`"
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    // Primitive receivers (str/vec/option/result/int/float/bool):
                    // suggest the closest method, e.g. `s.lenth()` → `str.length`.
                    let ns = match &other {
                        Type::Str => Some("str"),
                        Type::Array(_) => Some("vec"),
                        Type::Option(_) => Some("option"),
                        Type::Result(_, _) => Some("result"),
                        Type::Int => Some("int"),
                        Type::Float => Some("float"),
                        Type::Bool => Some("bool"),
                        _ => None,
                    };
                    if let Some(ns) = ns {
                        let prefix = format!("{ns}.");
                        let members: Vec<String> = self
                            .funcs
                            .keys()
                            .filter_map(|k| {
                                let stripped = k.strip_prefix("std.").unwrap_or(k.as_str());
                                if stripped.starts_with(&prefix)
                                    && !stripped[prefix.len()..].contains('.')
                                {
                                    Some(stripped[prefix.len()..].to_string())
                                } else {
                                    None
                                }
                            })
                            .collect();
                        let members_ref: Vec<&str> = members.iter().map(String::as_str).collect();
                        if let Some(suggestion) =
                            suggest_top3(field, &members_ref).into_iter().next()
                        {
                            let qualified = format!("{ns}.{suggestion}");
                            let desc = zz_checker_core::meta_for(&qualified)
                                .and_then(|m| m.description)
                                .unwrap_or("");
                            let note = if desc.is_empty() {
                                format!("did you mean `{ns}.{suggestion}`?")
                            } else {
                                format!("did you mean `{ns}.{suggestion}`? — {desc}")
                            };
                            let field_span = Span::new(span.end - field.len() as u32, span.end);
                            diag = diag.with_note(note).with_fixit(FixIt::safe(
                                field_span,
                                suggestion.to_string(),
                                "replace method name",
                            ));
                        } else if !members.is_empty() {
                            // No close spelling: list what does exist, most
                            // likely first (longest shared prefix with the
                            // typo: `lenght` → `len`), so the reader is not
                            // left guessing.
                            let mut names = members.clone();
                            names.sort();
                            names.dedup();
                            names.sort_by_key(|m| {
                                std::cmp::Reverse(zz_suggest::common_prefix_len_ci(field, m))
                            });
                            let shown: Vec<&str> =
                                names.iter().take(8).map(String::as_str).collect();
                            let more = if names.len() > shown.len() {
                                ", …"
                            } else {
                                ""
                            };
                            diag = diag.with_note(format!(
                                "available methods: {}{more}",
                                shown.join(", ")
                            ));
                        }
                    }
                    // Unimported-but-known std module root (`sqlz.open`
                    // without `import std.sqlz`): suggest the import even
                    // when the root name itself is bound to something else
                    // (partial binding / alias).
                    if parts.len() >= 2 && zz_checker_core::is_std_module_head(&parts[0]) {
                        let import_stmt = format!("import std.{}", parts[0]);
                        diag = diag.with_note(format!(
                            "add `{import_stmt}` at the top of the file to use `{joined}`"
                        ));
                        diag = diag.with_fixit(FixIt::safe(
                            Span::new(0, 0),
                            format!("{import_stmt}\n"),
                            "add import",
                        ));
                    }
                    self.errors.push(diag);
                    return Type::Error;
                }
            }
        }
        ty
    }
}
