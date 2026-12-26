//! Type checker: HM-lite inference, generics, patterns, exhaustiveness.

// State and shared helper types live in `zz_checker_core`.
pub use zz_checker_core::*;

use std::collections::HashMap;
use std::fs;
use std::process::Command;
use std::sync::Arc;
use zz_diag_core::{
    warning_at, DiagKind, ErrorCode, FixIt, LevelSet, LintGroup, LintLevel, SecondaryLabel,
    Severity,
};
use zz_scope::ScopeOps;

use zz_span_ast::ast::{Program, Stmt};
use zz_span_ast::span::Span;

use zz_frontend::bench_attr::is_bench_like;
use zz_frontend::test_attr::is_test_like;
use zz_infer::InferOps;
use zz_sigs::funcs::FuncOps;
use zz_structs::StructOps;
use zz_type_check::TypeCheckOps;
use zz_types::Type;

/// Type-check a whole program, seeded with bindings/funcs/structs from prior
/// REPL evals. Errors are collected (not fatal); the program should not run
/// if any are present.
pub fn check_program(
    program: &Program,
    initial_bindings: HashMap<String, Type>,
    initial_funcs: HashMap<String, FuncSig>,
    initial_structs: HashMap<String, StructSig>,
    initial_aliases: HashMap<String, AliasSig>,
    initial_enums: HashMap<String, EnumSig>,
    parse_errors: &[zz_diag_core::RawDiag],
) -> CheckResult {
    check_program_impl(
        program,
        initial_bindings,
        initial_funcs,
        initial_structs,
        initial_aliases,
        initial_enums,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        "",
        parse_errors,
        LevelSet::default(),
        CheckerConfig::default(),
    )
    .result
}

/// Like [`check_program`], but seeds the `const` (immutable) bindings from a
/// prior session so REPL snippets remember which names are immutable.
#[allow(clippy::too_many_arguments)]
pub fn check_program_with_consts(
    program: &Program,
    initial_bindings: HashMap<String, Type>,
    initial_funcs: HashMap<String, FuncSig>,
    initial_structs: HashMap<String, StructSig>,
    initial_aliases: HashMap<String, AliasSig>,
    initial_enums: HashMap<String, EnumSig>,
    initial_consts: HashMap<String, Span>,
    parse_errors: &[zz_diag_core::RawDiag],
) -> CheckResult {
    check_program_impl(
        program,
        initial_bindings,
        initial_funcs,
        initial_structs,
        initial_aliases,
        initial_enums,
        HashMap::new(),
        HashMap::new(),
        initial_consts,
        "",
        parse_errors,
        LevelSet::default(),
        CheckerConfig::default(),
    )
    .result
}

/// Like [`check_program`], but also returns a deep-resolved type annotation
/// map keyed by scoped expression key. The map is the typed view of the AST used
/// by the HIR builder for native codegen.
/// Like [`check_program`], but also returns a deep-resolved type annotation
/// map keyed by scoped expression key. The map is the typed view of the AST used
/// by the HIR builder for native codegen.
#[allow(clippy::too_many_arguments)]
pub fn check_program_typed(
    program: &Program,
    initial_bindings: HashMap<String, Type>,
    initial_funcs: HashMap<String, FuncSig>,
    initial_structs: HashMap<String, StructSig>,
    initial_aliases: HashMap<String, AliasSig>,
    initial_enums: HashMap<String, EnumSig>,
    initial_traits: HashMap<String, TraitSig>,
    initial_trait_impls: HashMap<String, Vec<String>>,
    parse_errors: &[zz_diag_core::RawDiag],
) -> (CheckResult, std::collections::HashMap<SpanKey, Type>) {
    let out = check_program_impl(
        program,
        initial_bindings,
        initial_funcs,
        initial_structs,
        initial_aliases,
        initial_enums,
        initial_traits,
        initial_trait_impls,
        HashMap::new(),
        "",
        parse_errors,
        LevelSet::default(),
        CheckerConfig {
            needs_span_types: true,
            ..Default::default()
        },
    );
    (out.result, out.span_types)
}

/// Like [`check_program`], but names the module under check (`fen` for
/// `fen.zz`) so bindings shadowing the module's own namespace (or an
/// imported one) warn instead of failing only at runtime (#376, #361).
/// The loader passes each module's namespace; merged programs and REPL
/// snippets pass `""` (no single owner).
#[allow(clippy::too_many_arguments)]
pub fn check_program_with_module_ns(
    program: &Program,
    initial_bindings: HashMap<String, Type>,
    initial_funcs: HashMap<String, FuncSig>,
    initial_structs: HashMap<String, StructSig>,
    initial_aliases: HashMap<String, AliasSig>,
    initial_enums: HashMap<String, EnumSig>,
    module_ns: &str,
    parse_errors: &[zz_diag_core::RawDiag],
) -> CheckResult {
    check_program_impl(
        program,
        initial_bindings,
        initial_funcs,
        initial_structs,
        initial_aliases,
        initial_enums,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        module_ns,
        parse_errors,
        LevelSet::default(),
        CheckerConfig::default(),
    )
    .result
}

/// Like [`check_program_with_module_ns`] but also returns the resolved
/// span types (needed by native codegen). Used by the AOT build path so
/// cached modules can skip re-type-checking while still providing
/// `span_types` for lowering.
#[allow(clippy::too_many_arguments)]
pub fn check_program_with_module_ns_typed(
    program: &Program,
    initial_bindings: HashMap<String, Type>,
    initial_funcs: HashMap<String, FuncSig>,
    initial_structs: HashMap<String, StructSig>,
    initial_aliases: HashMap<String, AliasSig>,
    initial_enums: HashMap<String, EnumSig>,
    initial_traits: HashMap<String, TraitSig>,
    initial_trait_impls: HashMap<String, Vec<String>>,
    module_ns: &str,
    parse_errors: &[zz_diag_core::RawDiag],
    levels: LevelSet,
    config: CheckerConfig,
) -> (CheckResult, HashMap<SpanKey, Type>) {
    let outcome = check_program_impl(
        program,
        initial_bindings,
        initial_funcs,
        initial_structs,
        initial_aliases,
        initial_enums,
        initial_traits,
        initial_trait_impls,
        HashMap::new(),
        module_ns,
        parse_errors,
        levels,
        config,
    );
    (outcome.result, outcome.span_types)
}

/// Core pass shared by [`check_program`], [`check_program_with_consts`],
/// [`check_program_with_module_ns`], and [`check_program_typed`].
// Eight params is the honest shape here (six seed maps + consts +
// module owner); a struct would churn every call site for no benefit.
#[allow(clippy::too_many_arguments)]
fn check_program_impl(
    program: &Program,
    initial_bindings: HashMap<String, Type>,
    initial_funcs: HashMap<String, FuncSig>,
    initial_structs: HashMap<String, StructSig>,
    initial_aliases: HashMap<String, AliasSig>,
    initial_enums: HashMap<String, EnumSig>,
    initial_traits: HashMap<String, TraitSig>,
    initial_trait_impls: HashMap<String, Vec<String>>,
    initial_consts: HashMap<String, Span>,
    module_ns: &str,
    parse_errors: &[zz_diag_core::RawDiag],
    levels: zz_diag_core::LevelSet,
    config: CheckerConfig,
) -> CheckerOutcome {
    // Resolve explicit decorators first: `@dec func f` becomes `f__inner` +
    // a same-signature wrapper, so all downstream passes see ordinary
    // functions and calls. Idempotent — already-expanded programs pass
    // through unchanged.
    //
    // Skip fast path: decorator-free programs (the common case) check
    // in place with zero cloning. HIR already expanded once upstream, so
    // without this every compile paid a second full-program deep clone
    // for a no-op re-expansion.
    let mut owned: Option<Program> = None;
    let mut decorator_errors = Vec::new();
    if zz_frontend::decorators::has_any_decorators(program) {
        let (expanded, errs) = zz_frontend::decorators::expand_program(program);
        decorator_errors = errs;
        owned = Some(expanded);
    }
    let program: &Program = owned.as_ref().map_or(program, |o| o);
    let mut checker = Checker::new(
        initial_bindings,
        initial_funcs,
        initial_structs,
        initial_aliases,
        initial_enums,
        initial_traits,
        initial_trait_impls,
        initial_consts,
    );
    checker.levels = levels;
    checker.config = config;
    checker.needs_span_types = config.needs_span_types;
    // Seed parse/lex errors so the checker can suppress spurious follow-on
    // warnings (e.g. unused variable on a declaration whose initializer had
    // a lex error like `f := 3.`).
    checker.errors.extend(parse_errors.iter().cloned());
    // Offset fresh-var ids above any `Var(id)` carried in seed signatures
    // from already-checked modules. Those ids were allocated by a previous
    // checker's unifier; reusing them here would unify unrelated types
    // across the module boundary. Only *unresolved* ids matter: a var bound in
    // the previous run is imported already resolved, and `unresolved_ids`
    // returns ascending, deduplicated ids, so the last one is the maximum.
    {
        let mut max_seen: Option<u32> = None;
        let bump = |max_seen: &mut Option<u32>, t: &Type| {
            if let Some(&id) = checker.unifier.unresolved_ids(t).last() {
                *max_seen = Some(max_seen.map_or(id, |m| m.max(id)));
            }
        };
        for ty in checker.env.iter().flat_map(|s| s.values()) {
            bump(&mut max_seen, ty);
        }
        for sig in checker.funcs.values() {
            for (_, pt) in &sig.params {
                bump(&mut max_seen, pt);
            }
            bump(&mut max_seen, &sig.ret);
        }
        for sig in checker.structs.values() {
            for (_, ft) in &sig.fields {
                bump(&mut max_seen, ft);
            }
        }
        if let Some(m) = max_seen {
            // Offset fresh-var ids above any unresolved Var(id) carried in
            // seed signatures from already-checked modules, so the new
            // checker never reuses ids that would collide with imported ones.
            checker
                .unifier
                .ensure_next_var_at_least(m.saturating_add(1));
        }
    }
    checker.errors.append(&mut decorator_errors);
    // Import hygiene for fully-qualified std paths (#227): only enforced
    // for loader-checked user modules (non-empty owner). Stdlib internals,
    // the REPL, and merged HIR programs pass "" and skip it.
    if !module_ns.is_empty() {
        checker.errors.extend(zz_lints::std_gate::lint_std_imports(
            program,
            module_ns,
            &checker.levels,
        ));
    }

    // Track which items are pub (for cross-module export).
    let mut pub_bindings_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pub_funcs_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pub_structs_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut pub_aliases_set: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Pass 0: pre-register struct/enum names with empty signatures so
    // fields and payloads may reference their own type (or each other,
    // in either order). Direct self-embedding (`kid: Node` — no array,
    // option, or other indirection) stays an error, reported when the
    // real signature lands in Pass 1/1b. The placeholders are always
    // overwritten below; a duplicate definition still errors there.
    //
    // Recursively walks into function and impl-method bodies so that
    // structs/enums defined inside a function body are registered before
    // any use site (e.g. `struct Point { ... }` then `Point{...}` in the
    // same function).
    fn collect_structs_enums(checker: &mut Checker, stmts: &[Stmt]) {
        // Sub-pass A: register every struct/enum name as a placeholder first,
        // so fields and payloads may reference their own type or each other
        // in *either* declaration order. Recurses into func/impl bodies so
        // locally-defined names are registered before any use site.
        for stmt in stmts {
            match stmt {
                Stmt::Struct { name, generics, .. } => {
                    let full_name = name.join(".");
                    let gen_names: Vec<String> = generics.iter().map(|g| g.name.clone()).collect();
                    checker
                        .structs
                        .entry(full_name.clone())
                        .or_insert_with(|| StructSig {
                            generics: gen_names.clone(),
                            fields: Vec::new(),
                        });
                }
                Stmt::Enum {
                    name,
                    generics,
                    variable,
                    ..
                } => {
                    let full_name = name.join(".");
                    let gen_names: Vec<String> = generics.iter().map(|g| g.name.clone()).collect();
                    checker
                        .enums
                        .entry(full_name.clone())
                        .or_insert_with(|| EnumSig {
                            generics: gen_names.clone(),
                            variants: Vec::new(),
                            variable: *variable,
                        });
                }
                Stmt::Func { body, .. } => {
                    collect_structs_enums(checker, &body.stmts);
                }
                Stmt::Impl { methods, .. } => {
                    for method in methods {
                        if let Stmt::Func { body, .. } = method {
                            collect_structs_enums(checker, &body.stmts);
                        }
                    }
                }
                _ => {}
            }
        }

        // Sub-pass B: now that every name is registered, resolve field and
        // payload types. Recurses into func/impl bodies so locally-defined
        // structs/enums also get their fields resolved.
        for stmt in stmts {
            match stmt {
                Stmt::Struct {
                    name,
                    generics,
                    fields,
                    ..
                } => {
                    let full_name = name.join(".");
                    let gen_names: Vec<String> = generics.iter().map(|g| g.name.clone()).collect();
                    let sig_fields = fields
                        .iter()
                        .map(|(fname, fty)| {
                            (fname.name.clone(), checker.ast_to_type(fty, &gen_names))
                        })
                        .collect();
                    if let Some(sig) = checker.structs.get_mut(&full_name) {
                        sig.fields = sig_fields;
                        sig.generics = gen_names;
                    }
                }
                Stmt::Enum {
                    name,
                    generics,
                    variants,
                    variable,
                    ..
                } => {
                    let full_name = name.join(".");
                    let gen_names: Vec<String> = generics.iter().map(|g| g.name.clone()).collect();
                    let mut resolved = Vec::new();
                    for (vname, payload) in variants {
                        let pty = payload.as_ref().map(|t| checker.ast_to_type(t, &gen_names));
                        resolved.push((vname.name.clone(), pty));
                    }
                    if let Some(sig) = checker.enums.get_mut(&full_name) {
                        sig.variants = resolved;
                        sig.generics = gen_names;
                        sig.variable = *variable;
                    }
                }
                Stmt::Func { body, .. } => {
                    collect_structs_enums(checker, &body.stmts);
                }
                Stmt::Impl { methods, .. } => {
                    for method in methods {
                        if let Stmt::Func { body, .. } = method {
                            collect_structs_enums(checker, &body.stmts);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    // Pass 1a: register type aliases. Raw targets are recorded first so
    // aliases may reference structs regardless of order; conversion to
    // resolved types happens after (nested aliases expand recursively
    // with cycle detection in `convert_alias`). Registered before struct
    // field resolution so struct fields can reference aliases
    // (e.g. `run: F` where `type F = func(int) -> int`).
    let mut seen_aliases = HashMap::new();
    for stmt in &program.stmts {
        if let Stmt::TypeAlias {
            name,
            generics,
            target,
            span,
            pub_,
            ..
        } = stmt
        {
            let full_name = name.join(".");
            if checker.structs.contains_key(&full_name) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!(
                        "duplicate definition of `{}` (a struct with the same name exists)",
                        full_name
                    ),
                    span: *span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*span);
                checker.errors.push(diag);
            }
            if let Some(prev) = seen_aliases.insert(full_name.clone(), *span) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!("duplicate definition of type alias `{}`", full_name),
                    span: *span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*span);
                checker.errors.push(diag);
                let mut diag = DiagKind::DuplicateDefinition {
                    name: "previous definition here".to_string(),
                    span: prev,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(prev);
                checker.errors.push(diag);
            }
            // Reject duplicate type parameters (`type P[T, T] = ...`).
            let mut seen = std::collections::HashSet::new();
            let mut gen_names = Vec::new();
            for g in generics {
                if !seen.insert(g.name.clone()) {
                    let mut diag = DiagKind::DuplicateDefinition {
                        name: format!(
                            "duplicate type parameter `{}` in alias `{}`",
                            g.name, full_name
                        ),
                        span: g.span,
                        custom_message: None,
                    }
                    .into_raw();
                    diag.span = Some(g.span);
                    checker.errors.push(diag);
                } else {
                    gen_names.push(g.name.clone());
                }
            }
            checker
                .alias_asts
                .insert(full_name.clone(), (gen_names, target.clone()));
            if *pub_ {
                pub_aliases_set.insert(full_name);
            }
        }
    }
    collect_structs_enums(&mut checker, &program.stmts);

    // Pass 1: register struct definitions (fields are resolved against the
    // struct registry, so structs may reference earlier structs). Structs
    // must be registered before functions so `func f(p: Point)` resolves.
    // Aliases are already registered (Pass 1a) so struct fields may
    // reference alias types.
    let mut seen_structs = HashMap::new();
    for stmt in &program.stmts {
        if let Stmt::Struct {
            name, span, pub_, ..
        } = stmt
        {
            let full_name = name.join(".");
            if let Some(prev) = seen_structs.insert(full_name.clone(), *span) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!("duplicate definition of struct `{}`", full_name),
                    span: *span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*span);
                checker.errors.push(diag);
                let mut diag = DiagKind::DuplicateDefinition {
                    name: "previous definition here".to_string(),
                    span: prev,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(prev);
                checker.errors.push(diag);
            }
            checker.collect_struct(stmt);
            if *pub_ {
                pub_structs_set.insert(full_name.clone());
            }
            // Track locally-defined structs for unused-field warnings
            // (separate from import-seeded structs in checker.structs).
            checker.local_structs.insert(full_name.clone());
        }
    }
    // Convert raw targets now that every struct and alias name is known.
    // (Moved after enum collection below: alias targets may name enums,
    // and enum payloads may name aliases — both tables must be complete
    // before either resolves. Conversion is lazy-safe regardless.)
    // Pass 1b: register user enums. Payload types resolve against the
    // struct and alias tables (already collected); alias conversion
    // runs after so targets may also reference enums.
    let mut seen_enums = HashMap::new();
    let mut pub_enums_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    for stmt in &program.stmts {
        if let Stmt::Enum {
            name,
            generics,
            variants,
            span,
            pub_,
            variable,
            ..
        } = stmt
        {
            let full_name = name.join(".");
            if checker.structs.contains_key(&full_name) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!(
                        "duplicate definition of `{}` (a struct with the same name exists)",
                        full_name
                    ),
                    span: *span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*span);
                checker.errors.push(diag);
            }
            if checker.alias_asts.contains_key(&full_name) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!(
                        "duplicate definition of `{}` (a type alias with the same name exists)",
                        full_name
                    ),
                    span: *span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*span);
                checker.errors.push(diag);
            }
            if let Some(prev) = seen_enums.insert(full_name.clone(), *span) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!("duplicate definition of enum `{}`", full_name),
                    span: *span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*span);
                checker.errors.push(diag);
                let mut diag = DiagKind::DuplicateDefinition {
                    name: "previous definition here".to_string(),
                    span: prev,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(prev);
                checker.errors.push(diag);
            }
            // Reject duplicate type parameters (`enum P[T, T]`).
            let mut seen_params = std::collections::HashSet::new();
            let mut gen_names = Vec::new();
            for g in generics {
                if !seen_params.insert(g.name.clone()) {
                    let mut diag = DiagKind::DuplicateDefinition {
                        name: format!(
                            "duplicate type parameter `{}` in enum `{}`",
                            g.name, full_name
                        ),
                        span: g.span,
                        custom_message: None,
                    }
                    .into_raw();
                    diag.span = Some(g.span);
                    checker.errors.push(diag);
                } else {
                    gen_names.push(g.name.clone());
                }
            }
            let mut resolved = Vec::new();
            for (vname, payload) in variants {
                let pty = payload
                    .as_ref()
                    .map(|t| checker.ast_to_type_inner(t, &gen_names));
                resolved.push((vname.name.clone(), pty));
            }
            checker.enums.insert(
                full_name.clone(),
                EnumSig {
                    generics: gen_names,
                    variants: resolved,
                    variable: *variable,
                },
            );
            if *pub_ {
                pub_enums_set.insert(full_name.clone());
            }
            checker.local_enums.insert(full_name.clone());
        }
    }
    let mut alias_names: Vec<String> = checker.alias_asts.keys().cloned().collect();
    // Deterministic order: HashMap iteration is random per process, and
    // whichever alias converts first names the cycle (`A -> B` vs
    // `B -> A`). Sorting pins one spelling across runs, processes, and
    // consumers (CLI, LSP, build cache) — the parity gate (#264) caught
    // this flapping between runs.
    alias_names.sort();
    for alias_name in alias_names {
        checker.convert_alias(&alias_name);
        checker.local_aliases.insert(alias_name.clone());
    }

    // Pass 1a-bis: register `trait` declarations. Method signatures carry
    // no bodies; `params[0]` is `Type::Named(SELF_TYPE_PARAM)` until a call
    // site substitutes the concrete receiver type. Traits are erased after
    // checking — codegen only needs the trait-impl table below.
    let mut pub_traits_set: std::collections::HashSet<String> = std::collections::HashSet::new();
    for stmt in &program.stmts {
        let Stmt::Trait {
            name,
            methods,
            pub_,
            deprecated: deprecated_opt,
            ..
        } = stmt
        else {
            continue;
        };
        let deprecated = *deprecated_opt;
        let tname = name.join(".");
        if checker.traits.contains_key(&tname) {
            // Already registered from the seed (cross-module pub trait
            // re-declared in the merged program). Keep the seed's
            // signature; re-registering would be idempotent anyway.
            continue;
        }
        let mut sigs: HashMap<String, FuncSig> = HashMap::new();
        let mut spans: HashMap<String, Span> = HashMap::new();
        for m in methods {
            if let Some(prev) = spans.get(&m.name) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!("duplicate method `{}` in trait `{tname}`", m.name),
                    span: m.span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(m.span);
                checker.errors.push(diag);
                let mut diag = DiagKind::DuplicateDefinition {
                    name: "previous definition here".to_string(),
                    span: *prev,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*prev);
                checker.errors.push(diag);
                continue;
            }
            // Every trait method takes `self` first (static dispatch needs
            // a receiver to route on).
            match m.params.first() {
                Some(p) if p.name.name == "self" => {}
                Some(p) => {
                    let mut diag = DiagKind::GenericBoundViolation {
                        ty: m.name.clone(),
                        bound: "self".into(),
                        span: p.name.span,
                        custom_message: Some(format!(
                            "trait method `{}` must take `self` as its first parameter",
                            m.name
                        )),
                    }
                    .into_raw();
                    diag.span = Some(p.name.span);
                    checker.errors.push(diag);
                    continue;
                }
                None => {
                    let mut diag = DiagKind::GenericBoundViolation {
                        ty: m.name.clone(),
                        bound: "self".into(),
                        span: m.span,
                        custom_message: Some(format!(
                            "trait method `{}` must take `self` as its first parameter",
                            m.name
                        )),
                    }
                    .into_raw();
                    diag.span = Some(m.span);
                    checker.errors.push(diag);
                    continue;
                }
            }
            if let Some(p) = m.params.first() {
                if p.ty.is_some() {
                    let mut diag = DiagKind::GenericBoundViolation {
                        ty: m.name.clone(),
                        bound: "self".into(),
                        span: p.name.span,
                        custom_message: Some(
                            "`self` takes no type annotation in a trait method".to_string(),
                        ),
                    }
                    .into_raw();
                    diag.span = Some(p.name.span);
                    checker.errors.push(diag);
                }
            }
            if let Some(dup) = m.params.iter().skip(1).find(|p| p.name.name == "self") {
                let mut diag = DiagKind::GenericBoundViolation {
                    ty: m.name.clone(),
                    bound: "self".into(),
                    span: dup.name.span,
                    custom_message: Some("`self` may only be the first parameter".to_string()),
                }
                .into_raw();
                diag.span = Some(dup.name.span);
                checker.errors.push(diag);
            }
            let params: Vec<(String, Type)> = m
                .params
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let ty = if i == 0 {
                        Type::Named(SELF_TYPE_PARAM.to_string())
                    } else {
                        match &p.ty {
                            Some(t) => checker.ast_to_type(t, &[]),
                            None => checker
                                .unifier
                                .fresh_var_at(p.name.span, "impl method param"),
                        }
                    };
                    (p.name.name.clone(), ty)
                })
                .collect();
            let ret = match &m.ret {
                Some(t) => checker.ast_to_type(t, &[]),
                None => Type::Unit,
            };
            spans.insert(m.name.clone(), m.span);
            sigs.insert(
                m.name.clone(),
                FuncSig {
                    generics: Vec::new(),
                    bounds: Vec::new(),
                    params,
                    has_default: m.params.iter().map(|p| p.default.is_some()).collect(),
                    ret,
                    is_extern: false,
                    readonly: false,
                    extern_c_symbol: None,
                },
            );
        }
        checker.traits.insert(
            tname.clone(),
            TraitSig {
                methods: sigs,
                deprecated,
            },
        );
        if *pub_ {
            pub_traits_set.insert(tname.clone());
        }
        checker.local_traits.insert(tname.clone());
    }

    // Pass 1b: register impl method signatures so method calls resolve.
    // Inherent (`impl KnownStruct`) → `funcs[Type.method]` (existing).
    // Extension (`impl` on builtins or unknown/cross-module types) →
    // `ext_methods[(TypeKey, method)]`, merged into `funcs` when no conflict.
    // Priority downstream: inherent → extension → stdlib. Builtin-wins and
    // orphan duplicates are compile errors here, not last-wins.
    let mut seen = HashMap::new();
    for stmt in &program.stmts {
        if let Stmt::Impl {
            name,
            generics: impl_generics,
            methods,
            trait_name,
            ..
        } = stmt
        {
            let type_name = name.join(".");
            let is_known_struct = checker.structs.contains_key(&type_name);
            let builtin_key = Checker::builtin_ext_key(&type_name);
            let type_key = builtin_key.unwrap_or_else(|| type_name.clone());
            // `impl` on a known enum is inherent, exactly like structs:
            // methods land in `funcs[Enum.method]` with historical
            // last-wins (re-checks of the same program stay idempotent
            // instead of tripping the extension orphan rule).
            // Trait impls: `impl Draw for Circle`. Validate that every trait
            // method is covered exactly once, register the method signatures
            // (so `item.draw()` resolves), and record the impl for bound
            // checking (`trait_impls[Draw] = [Circle]`). Handled after
            // `type_key` is known and before inherent/extension logic since
            // a trait impl is neither.
            if let Some(trait_path) = trait_name {
                check_trait_impl(
                    &mut checker,
                    &type_key,
                    trait_path,
                    methods,
                    stmt.span(),
                    module_ns,
                );
                continue;
            }
            // `impl` on a known enum is inherent, exactly like structs:
            // methods land in `funcs[Enum.method]` with historical
            // last-wins (re-checks of the same program stay idempotent
            // instead of tripping the extension orphan rule).
            let is_known_enum = checker.enums.contains_key(&type_name);
            let builtin_key = Checker::builtin_ext_key(&type_name);
            let is_extension = builtin_key.is_some() || !(is_known_struct || is_known_enum);
            let type_key = builtin_key.unwrap_or_else(|| type_name.clone());
            // Generic structs need a matching generic impl (`impl Box<T>`);
            // the parameters scope over every method below. Generic
            // enums follow the identical rule.
            let struct_generics: Vec<String> = checker
                .structs
                .get(&type_name)
                .map(|s| s.generics.clone())
                .unwrap_or_else(|| {
                    checker
                        .enums
                        .get(&type_name)
                        .map(|s| s.generics.clone())
                        .unwrap_or_default()
                });
            let impl_gen_names: Vec<String> =
                impl_generics.iter().map(|g| g.name.clone()).collect();
            if is_extension {
                if !impl_gen_names.is_empty() {
                    let mut diag = DiagKind::GenericBoundViolation {
                        ty: "impl".into(),
                        bound: "generic struct".into(),
                        span: stmt.span(),
                        custom_message: Some(format!(
                            "generic `impl` requires a generic struct (`{type_name}` is not one)"
                        )),
                    }
                    .into_raw();
                    diag.span = Some(stmt.span());
                    checker.errors.push(diag);
                }
            } else if struct_generics.len() != impl_gen_names.len() {
                // Name the item kind correctly (struct vs enum).
                let kind = if checker.enums.contains_key(&type_name) {
                    "enum"
                } else {
                    "struct"
                };
                if struct_generics.is_empty() {
                    let mut diag = DiagKind::GenericBoundViolation {
                        ty: kind.to_string(),
                        bound: "generic".into(),
                        span: stmt.span(),
                        custom_message: Some(format!(
                            "{kind} `{type_name}` is not generic (expected `impl {type_name}` without type parameters)"
                        )),
                    }
                    .into_raw();
                    diag.span = Some(stmt.span());
                    checker.errors.push(diag);
                } else {
                    let mut diag = DiagKind::GenericBoundViolation {
                        ty: format!("generic {kind} `{type_name}`"),
                        bound: "type parameter".into(),
                        span: stmt.span(),
                        custom_message: Some(format!(
                            "generic {kind} `{type_name}` takes {} type parameter{} (expected `impl {type_name}[{}]`)",
                            struct_generics.len(),
                            if struct_generics.len() == 1 { "" } else { "s" },
                            struct_generics.join(", "),
                        )),
                    }
                    .into_raw();
                    diag.span = Some(stmt.span());
                    checker.errors.push(diag);
                }
            } else {
                // Duplicate parameter names (`impl Box<T, T>`) shadow each
                // other in substitution maps; reject rather than guess.
                let mut seen_gen = std::collections::HashSet::new();
                for g in &impl_gen_names {
                    if !seen_gen.insert(g.clone()) {
                        let mut diag = DiagKind::DuplicateDefinition {
                            name: format!("duplicate type parameter `{g}` in `impl {type_name}`"),
                            span: stmt.span(),
                            custom_message: None,
                        }
                        .into_raw();
                        diag.span = Some(stmt.span());
                        checker.errors.push(diag);
                    }
                }
            }
            for method in methods {
                if let Stmt::Func {
                    name: mname,
                    params,
                    ret,
                    generics,
                    pub_: m_pub,
                    ..
                } = method
                {
                    let method_name = mname.join(".");
                    let full_name = format!("{}.{}", type_key, method_name);
                    // Track locally-declared impl methods so the unused-impl-method
                    // warning can scope itself to the current program (imported pub
                    // methods may be used externally).
                    checker
                        .local_impl_methods
                        .insert((type_key.clone(), method_name.clone()));
                    let method_gens: Vec<String> =
                        generics.iter().map(|g| g.name.name.clone()).collect();
                    // Impl parameters scope over every method (so the
                    // receiver's `Box<int>` unifies `T := int` at call
                    // sites through the existing instantiation path).
                    // A method parameter shadowing an impl parameter
                    // would collapse two distinct variables; reject it.
                    for g in generics {
                        if impl_gen_names.contains(&g.name.name) {
                            let mut diag = DiagKind::DuplicateDefinition {
                                name: format!(
                                    "type parameter `{}` shadows an `impl {}` parameter (rename one)",
                                    g.name.name, type_name
                                ),
                                span: g.name.span,
                                custom_message: None,
                            }
                            .into_raw();
                            diag.span = Some(g.name.span);
                            checker.errors.push(diag);
                        }
                    }
                    let gen_names: Vec<String> = impl_gen_names
                        .iter()
                        .cloned()
                        .chain(method_gens.iter().cloned())
                        .collect();
                    let gen_bounds: Vec<(String, Vec<zz_span_ast::ast::TraitBound>)> = generics
                        .iter()
                        .map(|g| (g.name.name.clone(), g.bounds.clone()))
                        .collect();
                    // Build params, replacing `self` with the receiver type
                    // (builtin mapped, else struct by name — generic structs
                    // keep their parameters as `Named` so calls instantiate
                    // them from the receiver). Enums erase to objects but
                    // keep their identity: `self` is `Type::Enum`, generic
                    // enums keeping their parameters as `Named` too.
                    let self_ty = if let Some(esig) = checker.enums.get(&type_name) {
                        Type::Enum(
                            type_name.clone(),
                            esig.generics
                                .iter()
                                .map(|g| Type::Named(g.clone()))
                                .collect(),
                        )
                    } else {
                        Checker::self_type_for_impl(
                            &type_name,
                            &type_key,
                            &impl_gen_names,
                            &mut checker.unifier,
                        )
                    };
                    let sig_params: Vec<(String, Type)> = params
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            let ty = if i == 0 && p.name.name == "self" {
                                self_ty.clone()
                            } else {
                                match &p.ty {
                                    Some(t) => checker.ast_to_type(t, &gen_names),
                                    None => {
                                        checker.unifier.fresh_var_at(p.name.span, "function param")
                                    }
                                }
                            };
                            (p.name.name.clone(), ty)
                        })
                        .collect();
                    let has_default: Vec<bool> =
                        params.iter().map(|p| p.default.is_some()).collect();
                    let sig_ret = match ret.as_ref() {
                        Some(t) => checker.ast_to_type(t, &gen_names),
                        None => checker.unifier.fresh_var_at(
                            ret.as_ref().map(|t| t.span).unwrap_or_default(),
                            "function return",
                        ),
                    };
                    let sig = crate::checker::FuncSig {
                        generics: gen_names,
                        bounds: gen_bounds,
                        params: sig_params,
                        has_default,
                        ret: sig_ret.clone(),
                        is_extern: false,
                        readonly: false,
                        extern_c_symbol: None,
                    };
                    // `convert_to_X` methods double as error-conversion impls.
                    if let Some(to_name) = method_name.strip_prefix("convert_to_") {
                        if to_name.is_empty() {
                            let mut diag = DiagKind::QuestionMarkOnNonResult {
                                ty: "convert_to_".into(),
                                span: method.span(),
                                custom_message: Some(
                                    "`convert_to_` must name a target type (e.g. `convert_to_MyErr`)"
                                        .to_string(),
                                ),
                            }
                            .into_raw();
                            diag.span = Some(method.span());
                            checker.errors.push(diag);
                        } else if matches!(sig_ret, Type::Var(_)) {
                            let mut diag = DiagKind::QuestionMarkOnNonResult {
                                ty: "conversion method".into(),
                                span: method.span(),
                                custom_message: Some(
                                    "conversion method must declare an explicit return type"
                                        .to_string(),
                                ),
                            }
                            .into_raw();
                            diag.span = Some(method.span());
                            checker.errors.push(diag);
                        } else if let Some(prev) = checker.convert_impls.get(&type_key) {
                            // V1: one conversion per source type (covers the
                            // spec's same-pair ambiguity and keeps runtime
                            // single-candidate dispatch sound).
                            checker.errors.push({
                                let mut diag = DiagKind::QuestionMarkOnNonResult {
                                    ty: type_key.clone(),
                                    span: method.span(),
                                    custom_message: Some(format!(
                                        "ambiguous conversion from `{}`: already converts to `{}`",
                                        type_key, prev.to_name
                                    )),
                                }
                                .into_raw();
                                diag.span = Some(method.span());
                                diag
                            });
                            let mut diag = DiagKind::DuplicateDefinition {
                                name: "previous conversion here".to_string(),
                                span: prev.span,
                                custom_message: None,
                            }
                            .into_raw();
                            diag.span = Some(prev.span);
                            checker.errors.push(diag);
                        } else {
                            checker.convert_impls.insert(
                                type_key.clone(),
                                ConvertImpl {
                                    from: self_ty.clone(),
                                    from_name: type_key.clone(),
                                    to: sig_ret.clone(),
                                    to_name: to_name.to_string(),
                                    func_name: full_name.clone(),
                                    span: method.span(),
                                },
                            );
                        }
                    }
                    if let Some(prev) = seen.insert(full_name.clone(), method.span()) {
                        let mut diag = DiagKind::DuplicateDefinition {
                            name: format!("duplicate definition of method `{}`", full_name),
                            span: method.span(),
                            custom_message: None,
                        }
                        .into_raw();
                        diag.span = Some(method.span());
                        checker.errors.push(diag);
                        let mut diag = DiagKind::DuplicateDefinition {
                            name: "previous definition here".to_string(),
                            span: prev,
                            custom_message: None,
                        }
                        .into_raw();
                        diag.span = Some(prev);
                        checker.errors.push(diag);
                        continue;
                    }
                    if !is_extension {
                        // Inherent methods keep historical last-wins across
                        // modules (pure-ZZ stdlib defines e.g. `Regexp.new`
                        // in more than one source); within-module duplicates
                        // are still rejected via `seen` above.
                        checker.funcs.insert(full_name.clone(), sig);
                    } else {
                        // Builtin-wins: an extension colliding with an existing
                        // inherent/stdlib method is an error naming the origin.
                        // Seeds are canonical (`std.*` only), so check the
                        // canonical spelling too (`str.length` collides with
                        // `std.str.length`).
                        if checker.funcs.contains_key(&full_name)
                            || canonical_std_name(&full_name)
                                .is_some_and(|c| checker.funcs.contains_key(&c))
                        {
                            let origin = if Checker::is_stdlib_method(&full_name) {
                                "defined in the standard library"
                            } else {
                                "already defined in another module (orphan rule: same (Type, method) in two modules)"
                            };
                            let mut diag = DiagKind::DuplicateDefinition {
                                name: format!(
                                    "extension method `{}` conflicts with an existing method {}",
                                    full_name, origin
                                ),
                                span: method.span(),
                                custom_message: None,
                            }
                            .into_raw();
                            diag.span = Some(method.span());
                            checker.errors.push(diag);
                            continue;
                        }
                        if let Some((_, prev_span)) = checker
                            .ext_methods
                            .get(&(type_key.clone(), method_name.clone()))
                        {
                            let mut diag = DiagKind::DuplicateDefinition {
                                name: format!(
                                    "duplicate extension method `{}` (orphan rule)",
                                    full_name
                                ),
                                span: method.span(),
                                custom_message: None,
                            }
                            .into_raw();
                            diag.span = Some(method.span());
                            checker.errors.push(diag);
                            let mut diag = DiagKind::DuplicateDefinition {
                                name: "previous definition here".to_string(),
                                span: *prev_span,
                                custom_message: None,
                            }
                            .into_raw();
                            diag.span = Some(*prev_span);
                            checker.errors.push(diag);
                            continue;
                        }
                        checker.ext_methods.insert(
                            (type_key.clone(), method_name.clone()),
                            (sig.clone(), method.span()),
                        );
                        // Merge so HIR/callgraph/codegen/runtime resolve it.
                        checker.funcs.insert(full_name.clone(), sig);
                    }
                    // Only `pub` methods are visible cross-module. `pub impl`
                    // is rejected by the parser, so `pub` goes on the method.
                    if *m_pub {
                        pub_funcs_set.insert(full_name);
                    }
                }
            }
        }
    }

    // Pass 1c: register all function signatures so recursion and mutual
    // recursion resolve.
    for stmt in &program.stmts {
        if let Stmt::Func {
            name,
            decorators,
            span,
            pub_,
            ..
        } = stmt
        {
            let full_name = name.join(".");
            if let Some(prev) = seen.insert(full_name.clone(), *span) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!("duplicate definition of function `{}`", full_name),
                    span: *span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*span);
                checker.errors.push(diag);
                let mut diag = DiagKind::DuplicateDefinition {
                    name: "previous definition here".to_string(),
                    span: prev,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(prev);
                checker.errors.push(diag);
            }
            checker.collect_func(stmt);
            if *pub_ {
                pub_funcs_set.insert(full_name.clone());
            }
            // Track locally-defined functions for unused-func warnings
            // (separate from stdlib-seeded functions in checker.funcs).
            checker.local_funcs.insert(full_name.clone());
            // Functions annotated with @test/@bench/@setup/@teardown are
            // invoked by the harness at runtime, not by direct calls, so
            // they must not trigger unused-func warnings.
            if decorators.iter().any(is_bench_like) || decorators.iter().any(is_test_like) {
                checker.test_funcs.insert(full_name);
            }
        }
        // Pass 1d: register `extern "C"` signatures (no bodies to check).
        if let Stmt::ExternBlock { items, .. } = stmt {
            for item in items {
                if let Some(prev) = seen.insert(item.name.name.clone(), item.span) {
                    let mut diag = DiagKind::DuplicateDefinition {
                        name: format!("duplicate definition of function `{}`", item.name.name),
                        span: item.span,
                        custom_message: None,
                    }
                    .into_raw();
                    diag.span = Some(item.span);
                    checker.errors.push(diag);
                    let mut diag = DiagKind::DuplicateDefinition {
                        name: "previous definition here".to_string(),
                        span: prev,
                        custom_message: None,
                    }
                    .into_raw();
                    diag.span = Some(prev);
                    checker.errors.push(diag);
                }
                checker.collect_extern(&item.name, &item.params, &item.ret, item.c_symbol.clone());
            }
        }
        // `@link` is collected in Pass 2 (check_stmt) to preserve order/dedup.
    }

    // Pass 2: check top-level statements in dependency order.
    //
    // 1. Imports first — module namespaces must be registered before any
    //    statement can reference `module.item` (e.g. `fs.delete` under
    //    `import std.fs`). Doing this first also suppresses the spurious
    //    "add import" hint for already-imported modules (#710).
    // 2. State declarations — env populated before function bodies so
    //    state vars are resolvable inside `atomic { }` blocks.
    // 3. Non-state declarations — variables enter the env before function
    //    bodies are checked, so `func main() { println(val) }` resolves
    //    `pub val := 10`. Type-inference errors for unresolved return types
    //    are deferred (see step 6) rather than emitted immediately.
    // 4. Function/impl bodies — return-type inference variables are
    //    resolved here (e.g. `func five() { return 5 }` binds its ret to
    //    `int`), which unblocks deferred declarations like `z := five()`.
    // 5. Everything else (non-decl, non-import statements).
    // 6. Resolve deferred type-inference errors: emit only if the type is
    //    still unresolved after all function bodies are checked.
    for stmt in &program.stmts {
        if matches!(stmt, Stmt::Import { .. }) {
            let scoped = !matches!(stmt, Stmt::Func { .. } | Stmt::Impl { .. });
            if scoped {
                checker.scope.push(Arc::from(TOP_SCOPE));
            }
            checker.check_stmt(stmt);
            if scoped {
                checker.scope.pop();
            }
        }
    }
    for stmt in &program.stmts {
        if let Stmt::Decl {
            name,
            pub_,
            is_state: true,
            ..
        } = stmt
        {
            // Track pub on Decl before checking.
            if *pub_ {
                pub_bindings_set.insert(name.name.clone());
            }
            let scoped = !matches!(stmt, Stmt::Func { .. } | Stmt::Impl { .. });
            if scoped {
                checker.scope.push(Arc::from(TOP_SCOPE));
            }
            checker.check_stmt(stmt);
            if scoped {
                checker.scope.pop();
            }
        }
    }
    for stmt in &program.stmts {
        if matches!(
            stmt,
            Stmt::Import { .. } | Stmt::Decl { is_state: true, .. }
        ) {
            continue;
        }
        if let Stmt::Decl { name, pub_, .. } = stmt {
            // Track pub on Decl before checking.
            if *pub_ {
                pub_bindings_set.insert(name.name.clone());
            }
        }
        let scoped = !matches!(stmt, Stmt::Func { .. } | Stmt::Impl { .. });
        if scoped {
            checker.scope.push(Arc::from(TOP_SCOPE));
        }
        checker.check_stmt(stmt);
        if scoped {
            checker.scope.pop();
        }
    }
    for stmt in &program.stmts {
        if matches!(stmt, Stmt::Func { .. } | Stmt::Impl { .. }) {
            let scoped = !matches!(stmt, Stmt::Func { .. } | Stmt::Impl { .. });
            if scoped {
                checker.scope.push(Arc::from(TOP_SCOPE));
            }
            checker.check_stmt(stmt);
            if scoped {
                checker.scope.pop();
            }
        }
    }
    // Z0019 (R3): top-level statements whose header expression splits two
    // different `state` reads across pure regions.
    let top_block = zz_span_ast::ast::Block {
        stmts: program.stmts.clone(),
        span: program.span,
        node_id: zz_span_ast::ast::NodeId::default(),
    };
    let z19 = zz_type_check::check_z0019_in_block(&checker, &top_block);
    checker.errors.extend(z19);

    // Z0013: state read before its declaration (earlier top-level statement).
    let mut state_decl_idx: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for (i, stmt) in program.stmts.iter().enumerate() {
        if let zz_frontend::ast::Stmt::Decl { name, is_state, .. } = stmt {
            if *is_state {
                state_decl_idx.insert(name.name.clone(), i);
            }
        }
    }
    for (i, stmt) in program.stmts.iter().enumerate() {
        for (sname, decl_idx) in &state_decl_idx {
            if *decl_idx > i && stmt_reads_state_name(stmt, sname) {
                let mut diag = DiagKind::ReadOfStateBeforeInit {
                    name: sname.clone(),
                    span: stmt.span(),
                    custom_message: Some(format!(
                        "read of `state` `{sname}` before its initializer ran\n\
                         hint: move the `state {sname}` declaration before this statement",
                        sname = sname
                    )),
                }
                .into_raw();
                diag.span = Some(stmt.span());
                checker.errors.push(diag);
            }
        }
    }

    // Step 6: resolve deferred type-inference errors. A declaration like
    // `z := five()` defers its "cannot infer type" error until `five`'s
    // body has been checked and its return-type variable resolved.
    for (name, span, value_hint) in std::mem::take(&mut checker.deferred_type_errors) {
        if let Some(ty) = checker.new_bindings.get(&name) {
            let rt = checker.unifier.resolve_deep(ty);
            // Error only when the unresolved var is at the top level of the
            // type (e.g. `n := task.join(h2)` → `Type::Var(fresh_var_T)` or
            // `f := |x| x` → `Type::Func([Var(_)], Var(_))`). Nested vars
            // inside containers (e.g. `[]` → `Type::Array(Var(fresh_var))`)
            // are OK: they represent empty containers with unknown element
            // types — those get the Z0071 usage-based hint below instead.
            let is_top_level_var = matches!(rt, Type::Var(_))
                || matches!(rt, Type::Func(ref ps, _) if ps.iter().any(|p| matches!(p, Type::Var(_))))
                || matches!(rt, Type::Func(_, ref ret) if matches!(ret.as_ref(), Type::Var(_)));
            if is_top_level_var {
                let mut diag = DiagKind::TypeMismatch {
                    expected: "concrete type".into(),
                    found: format!("`{name}`"),
                    context: None,
                    expected_span: None,
                    found_span: Some(span),
                    custom_message: Some(format!(
                        "cannot infer the type of `{name}`; add a type annotation"
                    )),
                }
                .into_raw();
                diag.span = Some(span);
                // Point at the construct whose type is unknown when the
                // variable recorded its origin (`f := |x| x` labels the
                // parameter `x`), instead of only the whole declaration.
                for id in checker.unifier.unresolved_ids(&rt) {
                    if let Some(origin) = checker.unifier.origin_of(id) {
                        if origin.span.start != origin.span.end {
                            diag = diag.with_secondary(SecondaryLabel {
                                span: origin.span,
                                message: format!(
                                    "the type of this {} is never inferred",
                                    origin.reason
                                ),
                            });
                        }
                    }
                }
                checker.errors.push(diag);
            } else if is_unresolved_container(&rt) {
                // Z0071: an unresolved container (e.g. `n := []`) whose element
                // type was pinned by later usage. Suggest a concrete annotation.
                let bare = name.rsplit('.').next().unwrap_or(&name);
                // Look up usage context under both the namespaced key
                // (module-level standalone checks) and the bare name (as
                // recorded by check_expr/check_arith for `n` in `n + 1`).
                let ctx = checker
                    .usage_context
                    .get(&name)
                    .or_else(|| checker.usage_context.get(bare));
                let suggested = match ctx {
                    Some(ctx) if ctx.used_arithmetic || ctx.used_as_index => {
                        Some("int".to_string())
                    }
                    Some(ctx) if ctx.used_as_string => Some("str".to_string()),
                    Some(ctx) => ctx.unified_with.as_ref().map(|ty| ty.to_string()),
                    None => None,
                };
                let Some(suggested) = suggested else {
                    continue;
                };
                // The binding key may be namespaced (`module.n`) for standalone
                // file checks; the fixit must use the bare name so the
                // replacement is valid source (`n: int = 0`).
                let bare = name.rsplit('.').next().unwrap_or(&name);
                // When retyping an empty container (`[]`) to a scalar, keep the
                // original literal (`[]`) would be wrong; suggest a default of
                // the suggested type instead.
                let default_literal = match suggested.as_str() {
                    "int" => "0",
                    "float" => "0.0",
                    "str" => "\"\"",
                    "bool" => "false",
                    _ => value_hint.as_str(),
                };
                let fixit_replacement = format!("{bare}: {suggested} = {default_literal}");
                let mut diag = DiagKind::InferenceHintFromUsage {
                    name: name.clone(),
                    suggested: suggested.clone(),
                    span,
                    custom_message: Some(format!(
                        "cannot infer the type of `{name}`; add a type annotation"
                    )),
                }
                .into_raw();
                diag.span = Some(span);
                diag = diag.with_note(format!(
                    "usage suggests `{suggested}`; write `{bare}: {suggested} = {default_literal}`"
                ));
                diag = diag.with_fixit(FixIt::safe(span, fixit_replacement, "add type annotation"));
                checker.errors.push(diag);
            }
        }
    }

    // Step 7: solve generic-bound obligations recorded at call sites. A
    // generic argument is often still an inference variable when the call is
    // checked (`need(xs[0])` before `xs` is pinned), so bounds are validated
    // against the final unifier state instead of eagerly.
    checker.solve_deferred_bounds();

    if std::env::var("ZZ_EXPLAIN_INFERENCE").is_ok() {
        checker.explain_inference();
    }

    // Phase 1: default unresolved integer literals to `int` at module end
    // (covers top-level code not inside any function body).
    for vd in &checker.infer_ctxt.vars {
        if vd.origin.reason == "integer literal" {
            if let Type::Var(id) = &vd.value {
                if let Some(default) = &vd.default {
                    checker.unifier.bind_if_unresolved(*id, default.clone());
                }
            }
        }
    }

    // Finalize: bindings that still contain inference variables were already
    // reported inline (see check_stmt `Let`); skip them so the session never
    // seeds an unresolved type.
    let mut bindings = HashMap::new();
    for (name, ty) in &checker.new_bindings {
        let rt = checker.unifier.resolve_deep(ty);
        if !zz_infer::contains_var(&rt) {
            bindings.insert(name.clone(), rt);
        }
    }

    // Populate pub_names so unused-warning logic can skip pub items.
    checker.pub_names = pub_bindings_set
        .union(&pub_funcs_set)
        .chain(pub_structs_set.iter())
        .chain(pub_aliases_set.iter())
        .chain(pub_enums_set.iter())
        .chain(pub_traits_set.iter())
        .cloned()
        .collect();

    // Emit unused variable warnings for the global scope (the top scope
    // is never popped, so pop_scope's check never fires for it).
    checker.emit_global_unused_warnings();

    // Emit unused private-function warnings. A top-level function that is
    // never referenced (its name never appears in `used_names`) is dead
    // code. Only check functions defined in the current program
    // (`local_funcs`) — stdlib-seeded functions are not dead code just
    // because a particular module doesn't call them. Skip pub functions
    // (cross-module users), extern functions (linker users), methods
    // (`Type.method`, dispatched separately), `_`-prefixed names (already
    // silenced for variables), `main` (the runtime entry point), and
    // test/bench/setup/teardown functions (invoked by the harness at
    // runtime, not by direct calls in source).
    // `main` is the runtime entry point: it may be defined bare (`main`) or
    // qualified by its module namespace (`<ns>.main`), so skip either form.
    // Test/bench/setup/teardown functions are invoked by the harness at
    // runtime, not by direct calls, so they must not trigger unused-func
    // warnings either.
    // Collect declarations that requested @lint(allow = ...) but suppressed
    // nothing, for Z0083 dead-suppression detection.
    let mut decl_requested_allow: Vec<(String, LintGroup)> = Vec::new();
    let mut decl_suppressed: std::collections::HashSet<(String, LintGroup)> =
        std::collections::HashSet::new();

    for name in &checker.local_funcs {
        // Consult @lint levels first, before early-return checks.
        let decl_levels = checker
            .decl_lint_levels
            .get(name)
            .unwrap_or(&checker.levels);
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Allow {
            decl_requested_allow.push((name.clone(), LintGroup::Unused));
        }
        let is_main = name == "main" || name.ends_with(".main");
        if is_main
            || checker.test_funcs.contains(name.as_str())
            || pub_funcs_set.contains(name.as_str())
            || name.starts_with('_')
            || checker.used_names.contains(name.as_str())
        {
            continue;
        }
        if !decl_levels.is_enabled(LintGroup::Unused) {
            decl_suppressed.insert((name.clone(), LintGroup::Unused));
            continue;
        }
        let mut diag = zz_diag_core::warning(format!(
            "unused private function `{name}`, consider prefixing with `_{name}` or removing it"
        ))
        .with_note("function is never called or referenced");
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Deny {
            diag = diag.with_severity(Severity::Error);
        }
        checker.errors.push(diag);
    }
    // Emit unused enum variant warnings. A variant that is never
    // constructed or pattern-matched is dead code. Only check enums
    // defined in the current program — pub enums may be used externally.
    // Skip `_`-prefixed variant names.
    for (ename, esig) in &checker.enums {
        if checker.pub_names.contains(ename.as_str()) {
            continue;
        }
        // Consult @lint levels first, before early-return checks.
        let decl_levels = checker
            .decl_lint_levels
            .get(ename)
            .unwrap_or(&checker.levels);
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Allow {
            decl_requested_allow.push((ename.clone(), LintGroup::Unused));
        }
        for (vname, _) in &esig.variants {
            if vname.starts_with('_')
                || checker
                    .used_enum_variants
                    .contains(&(ename.to_string(), vname.to_string()))
            {
                continue;
            }
            if !decl_levels.is_enabled(LintGroup::Unused) {
                decl_suppressed.insert((ename.clone(), LintGroup::Unused));
                continue;
            }
            let mut diag = zz_diag_core::warning(
                format!(
                    "unused enum variant `{ename}.{vname}`, consider prefixing with `_{vname}` or removing it"
                ),
            )
            .with_note("variant is never constructed or pattern-matched");
            if decl_levels.level_for(LintGroup::Unused) == LintLevel::Deny {
                diag = diag.with_severity(Severity::Error);
            }
            checker.errors.push(diag);
        }
    }

    // Emit unused struct field warnings. A field that is never read is
    // dead code. Only check structs defined in the current program — pub
    // structs may be used externally. Skip `_`-prefixed field names.
    // Import-seeded structs (e.g. `lib.Point`) are owned by another module
    // and must not trigger dead-field warnings here.
    for sname in &checker.local_structs {
        let Some(ssig) = checker.structs.get(sname) else {
            continue;
        };
        if checker.pub_names.contains(sname.as_str()) {
            continue;
        }
        // Consult @lint levels first, before early-return checks.
        let decl_levels = checker
            .decl_lint_levels
            .get(sname)
            .unwrap_or(&checker.levels);
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Allow {
            decl_requested_allow.push((sname.clone(), LintGroup::Unused));
        }
        for (fname, _) in &ssig.fields {
            if fname.starts_with('_')
                || checker
                    .used_struct_fields
                    .contains(&(sname.clone(), fname.to_string()))
            {
                continue;
            }
            if !decl_levels.is_enabled(LintGroup::Unused) {
                decl_suppressed.insert((sname.clone(), LintGroup::Unused));
                continue;
            }
            let mut diag = DiagKind::UnusedField {
                struct_name: sname.clone(),
                field: fname.clone(),
                span: Span::new(0, 0),
                custom_message: None,
            }
            .into_raw();
            if decl_levels.level_for(LintGroup::Unused) == LintLevel::Deny {
                diag = diag.with_severity(Severity::Error);
            }
            checker.errors.push(diag);
        }
    }

    // Emit unused struct warnings. A struct that is never used as a type
    // is dead code. Only check structs defined in the current program.
    for sname in &checker.local_structs {
        // Consult @lint levels first, before early-return checks, so we
        // record all Allow requests even for used declarations.
        let decl_levels = checker
            .decl_lint_levels
            .get(sname)
            .unwrap_or(&checker.levels);
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Allow {
            decl_requested_allow.push((sname.clone(), LintGroup::Unused));
        }
        if checker.pub_names.contains(sname.as_str())
            || sname.starts_with('_')
            || checker.used_struct_names.contains(sname.as_str())
        {
            continue;
        }
        if !decl_levels.is_enabled(LintGroup::Unused) {
            decl_suppressed.insert((sname.clone(), LintGroup::Unused));
            continue;
        }
        let mut diag = DiagKind::UnusedStruct {
            name: sname.clone(),
            span: Span::new(0, 0),
            custom_message: None,
        }
        .into_raw();
        diag = diag.with_note("struct is never used");
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Deny {
            diag = diag.with_severity(Severity::Error);
        }
        checker.errors.push(diag);
    }

    // Emit unused enum warnings. An enum that is never used as a type
    // is dead code. Only check enums defined in the current program.
    for ename in &checker.local_enums {
        if checker.pub_names.contains(ename.as_str())
            || ename.starts_with('_')
            || checker.used_enum_names.contains(ename.as_str())
        {
            continue;
        }
        // Consult @lint levels first, before early-return checks.
        let decl_levels = checker
            .decl_lint_levels
            .get(ename)
            .unwrap_or(&checker.levels);
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Allow {
            decl_requested_allow.push((ename.clone(), LintGroup::Unused));
        }
        if checker.pub_names.contains(ename.as_str())
            || ename.starts_with('_')
            || checker.used_enum_names.contains(ename.as_str())
        {
            continue;
        }
        if !decl_levels.is_enabled(LintGroup::Unused) {
            decl_suppressed.insert((ename.clone(), LintGroup::Unused));
            continue;
        }
        let mut diag =
            zz_diag_core::warning(format!("unused enum `{ename}`")).with_note("enum is never used");
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Deny {
            diag = diag.with_severity(Severity::Error);
        }
        checker.errors.push(diag);
    }

    // Emit unused trait warnings. A trait that is never used as a bound
    // is dead code. Only check traits defined in the current program.
    for tname in &checker.local_traits {
        if checker.pub_names.contains(tname.as_str())
            || tname.starts_with('_')
            || checker.used_trait_names.contains(tname.as_str())
        {
            continue;
        }
        // Consult @lint levels first, before early-return checks.
        let decl_levels = checker
            .decl_lint_levels
            .get(tname)
            .unwrap_or(&checker.levels);
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Allow {
            decl_requested_allow.push((tname.clone(), LintGroup::Unused));
        }
        if checker.pub_names.contains(tname.as_str())
            || tname.starts_with('_')
            || checker.used_trait_names.contains(tname.as_str())
        {
            continue;
        }
        if !decl_levels.is_enabled(LintGroup::Unused) {
            decl_suppressed.insert((tname.clone(), LintGroup::Unused));
            continue;
        }
        let mut diag = zz_diag_core::warning(format!(
            "unused trait `{tname}`, consider prefixing with `_{tname}` or removing it"
        ))
        .with_note("trait is never used as a bound");
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Deny {
            diag = diag.with_severity(Severity::Error);
        }
        checker.errors.push(diag);
    }

    // Emit unused type alias warnings. An alias that is never used as a
    // type is dead code. Only check aliases defined in the current program.
    for name in checker.local_aliases.iter() {
        if checker.pub_names.contains(name.as_str())
            || name.starts_with('_')
            || checker.used_aliases.contains(name.as_str())
        {
            continue;
        }
        // Consult @lint levels first, before early-return checks.
        let decl_levels = checker
            .decl_lint_levels
            .get(name)
            .unwrap_or(&checker.levels);
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Allow {
            decl_requested_allow.push((name.clone(), LintGroup::Unused));
        }
        if checker.pub_names.contains(name.as_str())
            || name.starts_with('_')
            || checker.used_aliases.contains(name.as_str())
        {
            continue;
        }
        if !decl_levels.is_enabled(LintGroup::Unused) {
            decl_suppressed.insert((name.clone(), LintGroup::Unused));
            continue;
        }
        let mut diag = DiagKind::UnusedAlias {
            name: name.clone(),
            span: Span::new(0, 0),
            custom_message: Some(format!(
                "unused type alias `{name}`, consider prefixing with `_{name}` or removing it"
            )),
        }
        .into_raw();
        diag = diag.with_note("type alias is never referenced");
        if decl_levels.level_for(LintGroup::Unused) == LintLevel::Deny {
            diag = diag.with_severity(Severity::Error);
        }
        checker.errors.push(diag);
    }

    // Emit unused const warnings. A const that is never read is dead code.
    // Only check consts defined in the current program at module level.
    for cname in &checker.local_consts {
        if checker.pub_names.contains(cname.as_str())
            || cname.starts_with('_')
            || checker.used_const_names.contains(cname.as_str())
        {
            continue;
        }
        let mut diag = DiagKind::UnusedConst {
            name: cname.clone(),
            span: Span::new(0, 0),
            custom_message: Some(format!(
                "unused const `{cname}`, consider prefixing with `_{cname}` or removing it"
            )),
        }
        .into_raw();
        diag = diag.with_note("const is never read");
        checker.errors.push(diag);
    }

    // Emit unused impl method warnings. An impl method that is never called
    // is dead code. Only check methods defined in the current program
    // (`local_impl_methods`) — imported pub methods may be used externally.
    // Skip pub methods (cross-module users), `_`-prefixed names, and methods
    // that are actually called (recorded in `used_impl_methods` at call
    // sites). Trait-impl methods are included; they are declared in-program.
    for (tname, mname) in &checker.local_impl_methods {
        let full_name = format!("{tname}.{mname}");
        if checker.pub_names.contains(tname.as_str())
            || pub_funcs_set.contains(full_name.as_str())
            || mname.starts_with('_')
            || checker
                .used_impl_methods
                .contains_key(&(tname.clone(), mname.clone()))
        {
            continue;
        }
        checker.errors.push(
            zz_diag_core::warning(format!(
                "unused impl method `{full_name}`, consider prefixing with `_{mname}` or removing it"
            ))
            .with_note("method is never called"),
        );
    }

    // Z0083: dead-lint-suppression detection for declarations with
    // @lint(allow = ...) that suppress nothing. Only emitted when
    // --warn-dead-suppression is enabled.
    // Functions are handled by body-scoped detection in zz_type_check;
    // here we only check non-function declarations (struct, enum, trait,
    // alias) that have no body to suppress warnings in.
    if config.warn_dead_suppression {
        for (decl_name, group) in &decl_requested_allow {
            // Skip functions: body-scoped detection in check_func_body
            // already emits Z0083 for them.
            if checker.local_funcs.contains(decl_name.as_str()) {
                continue;
            }
            if !decl_suppressed.contains(&(decl_name.clone(), *group)) {
                let group_name = match group {
                    LintGroup::Unused => "unused",
                    LintGroup::Match => "match",
                    LintGroup::Naming => "naming",
                    LintGroup::Style => "style",
                };
                let diag = warning_at(
                    format!("@lint(allow = '{group_name}') on '{decl_name}' suppresses nothing"),
                    Span::new(0, 0),
                )
                .with_code(ErrorCode(83));
                checker.errors.push(diag);
            }
        }
    }

    // Build pub-only maps for cross-module export. Signature types are
    // deep-resolved so inferred returns (e.g. `ping()` with no annotation
    // unifies its ret var to `unit` during body checking) export as
    // concrete types, never as the defining checker's `Var(id)` — a bare
    // id would collide with the importer's own fresh vars.
    let pub_bindings: HashMap<String, Type> = bindings
        .iter()
        .filter(|(k, _)| pub_bindings_set.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    // A pub signature whose types still hold an inference variable after
    // deep resolution must not be exported: a bare `Var(id)` would collide
    // with the importer's own fresh vars and silently mis-type downstream
    // code. Report and exclude such items instead of exporting them broken.
    let mut unresolved_pub_items: Vec<String> = Vec::new();
    let mark_var = |sig: &FuncSig| {
        sig.params.iter().any(|(_, t)| zz_infer::contains_var(t))
            || zz_infer::contains_var(&sig.ret)
    };
    let pub_funcs: HashMap<String, FuncSig> = checker
        .funcs
        .iter()
        .filter(|(k, _)| pub_funcs_set.contains(k.as_str()))
        .map(|(k, v)| {
            let mut sig = v.clone();
            sig.params = sig
                .params
                .iter()
                .map(|(n, t)| (n.clone(), checker.unifier.resolve_deep(t)))
                .collect();
            sig.ret = checker.unifier.resolve_deep(&sig.ret);
            let unresolved = mark_var(&sig);
            if unresolved {
                unresolved_pub_items.push(k.clone());
            }
            (k.clone(), sig, unresolved)
        })
        .filter(|(_, _, unresolved)| !unresolved)
        .map(|(k, sig, _)| (k, sig))
        .collect();
    let pub_structs: HashMap<String, StructSig> = checker
        .structs
        .iter()
        .filter(|(k, _)| pub_structs_set.contains(k.as_str()))
        .map(|(k, v)| {
            let mut sig = v.clone();
            sig.fields = sig
                .fields
                .iter()
                .map(|(n, t)| (n.clone(), checker.unifier.resolve_deep(t)))
                .collect();
            let unresolved = sig.fields.iter().any(|(_, t)| zz_infer::contains_var(t));
            if unresolved {
                unresolved_pub_items.push(k.clone());
            }
            (k.clone(), sig, unresolved)
        })
        .filter(|(_, _, unresolved)| !unresolved)
        .map(|(k, sig, _)| (k, sig))
        .collect();
    let pub_aliases: HashMap<String, AliasSig> = checker
        .aliases
        .iter()
        .filter(|(k, _)| pub_aliases_set.contains(k.as_str()))
        .map(|(k, v)| {
            let mut sig = v.clone();
            sig.target = checker.unifier.resolve_deep(&sig.target);
            let unresolved = zz_infer::contains_var(&sig.target);
            if unresolved {
                unresolved_pub_items.push(k.clone());
            }
            (k.clone(), sig, unresolved)
        })
        .filter(|(_, _, unresolved)| !unresolved)
        .map(|(k, sig, _)| (k, sig))
        .collect();
    for name in &unresolved_pub_items {
        let mut diag = DiagKind::TypeInferenceFailed {
            name: name.clone(),
            span: Span::new(0, 0),
            custom_message: Some(format!(
                "cannot export `pub` item `{name}`: its type still contains an unresolved inference variable; annotate parameter, field, or return types explicitly",
            )),
        }
        .into_raw();
        diag.span = Some(Span::new(0, 0));
        checker.errors.push(diag);
    }

    // Deep-resolve the recorded span types now that all unification is done.
    // Skip any that still contain inference variables (unresolvable at
    // compile time — the node lowers dynamically).
    //
    // Variant constructors are the exception: default their unconstrained
    // payload parameters to `unit` first, the same rule that validates
    // annotated declarations (`.ok(42)` is `Result<int, unit>`, `.none` is
    // `Option<unit>`). The outer constructor is what method dispatch needs —
    // `.ok(42).unwrap_or(0)` has to resolve `result.unwrap_or`, not the
    // same-named `option` twin — and dropping the entry because the *payload*
    // position was unconstrained lost exactly that: the AOT fell back to its
    // arity-based namespace guess (`option` precedes `result`) and called
    // `option.unwrap_or` on a `Result` value, while the VM dispatched on the
    // value and printed the answer (#505). Variant payloads erase to
    // `zz_value`, so defaulting matches the runtime representation. Arrays and
    // dicts keep the drop: their element types select the unboxed
    // representation, which cannot be guessed.
    let mut span_types: std::collections::HashMap<SpanKey, Type> = std::collections::HashMap::new();
    for (key, ty) in &checker.span_types {
        let mut rt = checker.unifier.resolve_deep(ty);
        if zz_infer::contains_var(&rt)
            && matches!(rt, Type::Option(_) | Type::Result(_, _) | Type::Enum(_, _))
        {
            zz_infer::default_variant_vars(&mut rt);
        }
        if !zz_infer::contains_var(&rt) {
            span_types.insert(key.clone(), rt);
        }
    }

    // Resolve instantiation type arguments recorded on resolutions now that
    // all inference is complete (same timing as `span_types`).
    let mut resolutions = std::mem::take(&mut checker.resolutions);
    for res in resolutions.values_mut() {
        match res {
            Resolution::CallTarget { type_args, .. }
            | Resolution::MethodTarget { type_args, .. }
            | Resolution::Instantiation { type_args, .. } => {
                for t in type_args.iter_mut() {
                    *t = checker.unifier.resolve_deep(t);
                }
            }
            Resolution::FieldIndex { .. }
            | Resolution::VariantId { .. }
            | Resolution::Coercion { .. } => {}
        }
    }

    // Top-level `const` bindings (name → declaration span) for session
    // persistence across REPL snippets.
    let const_bindings: HashMap<String, Span> =
        checker.const_env.first().cloned().unwrap_or_default();
    // Resolve each `try` site to its conversion function name so native
    // codegen can emit the call directly. `try_resolutions` holds the impl
    // span; join it against the `convert_to_` registries:
    //   1. inherent `convert_impls` (span match → func_name),
    //   2. extension methods (span match → `Type.method`),
    //   3. anything else → identity (matches the checker's fallbacks).
    let mut try_converts: HashMap<Span, Option<String>> = HashMap::new();
    for (span, impl_span) in &checker.try_resolutions {
        let func_name: Option<String> = match impl_span {
            None => None,
            Some(ispan) => {
                if let Some(c) = checker.convert_impls.values().find(|c| c.span == *ispan) {
                    Some(c.func_name.clone())
                } else if let Some(((tkey, mname), _)) = checker
                    .ext_methods
                    .iter()
                    .find(|(_, (_, mspan))| *mspan == *ispan)
                {
                    Some(format!("{tkey}.{mname}"))
                } else {
                    None
                }
            }
        };
        try_converts.insert(*span, func_name);
    }

    // Enum payloads are resolved concrete at collection (no inference
    // variables can appear), so `pub` enums export as-is.
    let pub_enums: HashMap<String, EnumSig> = pub_enums_set
        .iter()
        .filter_map(|k| checker.enums.get(k).cloned().map(|v| (k.clone(), v)))
        .collect();

    let pub_traits: HashMap<String, TraitSig> = pub_traits_set
        .iter()
        .filter_map(|k| checker.traits.get(k).cloned().map(|v| (k.clone(), v)))
        .collect();

    let traits = checker.traits.clone();
    let trait_impls = checker.trait_impls.clone();

    // Dedup exact-duplicate diagnostics: same message at the same span
    // emitted more than once (defensive — the annotation cache already
    // prevents most repeats). Same message at a *different* span is a
    // distinct problem and is kept, so real errors are never hidden.
    {
        let mut seen: std::collections::HashSet<(String, Option<Span>)> =
            std::collections::HashSet::new();
        checker
            .errors
            .retain(|e| seen.insert((e.message.clone(), e.span)));
    }

    // Verify that declared `extern "C"` symbols exist in linked libraries.
    // Requires a C toolchain; degrades to a warning when unavailable so
    // `zz check` never hard-fails solely because no C compiler is present.
    verify_extern_symbols(&mut checker);

    CheckerOutcome {
        result: CheckResult {
            errors: checker.errors,
            bindings,
            funcs: checker.funcs,
            structs: checker.structs,
            aliases: checker.aliases,
            enums: checker.enums,
            try_resolutions: checker.try_resolutions,
            try_converts,
            link_libs: checker.link_libs,
            const_bindings,
            pub_bindings,
            pub_funcs,
            pub_structs,
            pub_aliases,
            pub_enums,
            pub_traits,
            traits,
            trait_impls,
            symbol_map: checker.symbol_map.clone(),
            coercions: std::mem::take(&mut checker.coercions),
            resolutions,
        },
        span_types,
    }
}

/// Validate `impl Trait for Type { ... }`:
/// - every trait method is implemented exactly once, no extras,
/// - signatures match after substituting `Self` → implementing type,
/// - register method signatures as `{type}.{method}` so bodies are checked
///   by `check_stmt_impl` and calls resolve,
/// - record `trait_impls[trait] = [type]` for bound checking.
fn check_trait_impl(
    checker: &mut Checker,
    type_key: &str,
    trait_path: &[String],
    methods: &[Stmt],
    span: Span,
    module_ns: &str,
) {
    let trait_key = trait_path.join(".");
    let tsig = match checker.traits.get(&trait_key) {
        Some(s) => s.clone(),
        None => {
            let mut diag = DiagKind::GenericBoundViolation {
                ty: type_key.to_string(),
                bound: trait_key.clone(),
                span,
                custom_message: Some(format!("unknown trait `{trait_key}` in `impl`")),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            return;
        }
    };

    // Orphan rule (coherence part 1): implementing a foreign trait for a
    // foreign type is rejected. A trait/type is "local" if it is defined in
    // the module currently being checked (tracked by local_traits /
    // local_structs / local_enums); builtin types count as local.
    let type_foreign = !checker.local_structs.contains(type_key)
        && !checker.local_enums.contains(type_key)
        && !is_builtin_type_key(type_key);
    if !checker.local_traits.contains(&trait_key) && type_foreign {
        let mut diag = DiagKind::GenericBoundViolation {
            ty: type_key.to_string(),
            bound: trait_key.clone(),
            span,
            custom_message: Some(format!(
                "orphan impl: cannot implement foreign trait `{trait_key}` for foreign type `{type_key}`"
            )),
        }
        .into_raw();
        diag.span = Some(span);
        checker.errors.push(diag);
        return;
    }

    // Collect impl method sigs: params[0] = receiver (the implementing type),
    // remaining params + ret from the method declaration.
    let mut impl_sigs: HashMap<String, FuncSig> = HashMap::new();
    let mut impl_names: HashMap<String, Span> = HashMap::new();
    for method in methods {
        if let Stmt::Func {
            name,
            params,
            ret,
            span: mspan,
            ..
        } = method
        {
            let mname = name.join(".");
            if let Some(prev) = impl_names.insert(mname.clone(), *mspan) {
                let mut diag = DiagKind::DuplicateDefinition {
                    name: format!(
                        "duplicate method `{mname}` in `impl {trait_key} for {type_key}`"
                    ),
                    span: *mspan,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(*mspan);
                checker.errors.push(diag);
                let mut diag = DiagKind::DuplicateDefinition {
                    name: "previous definition here".to_string(),
                    span: prev,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(prev);
                checker.errors.push(diag);
                continue;
            }
            let mut sig_params: Vec<(String, Type)> = Vec::new();
            for (i, p) in params.iter().enumerate() {
                let ty = if i == 0 {
                    // `self` is untyped by the trait grammar: the receiver is
                    // the implementing type, as a struct so field access
                    // inside the method body resolves (`Type::Struct`, not
                    // `Type::Named`).
                    Type::Struct(type_key.to_string(), Vec::new())
                } else {
                    match &p.ty {
                        Some(t) => checker.ast_to_type(t, &[]),
                        None => checker
                            .unifier
                            .fresh_var_at(p.name.span, "trait method param"),
                    }
                };
                sig_params.push((p.name.name.clone(), ty));
            }
            let sig_ret = match ret {
                Some(t) => checker.ast_to_type(t, &[]),
                None => Type::Unit,
            };
            impl_sigs.insert(
                mname.clone(),
                FuncSig {
                    generics: Vec::new(),
                    bounds: Vec::new(),
                    params: sig_params,
                    has_default: params.iter().map(|p| p.default.is_some()).collect(),
                    ret: sig_ret,
                    is_extern: false,
                    readonly: false,
                    extern_c_symbol: None,
                },
            );
        }
    }

    // Every trait method must be implemented with a matching signature.
    for (mname, tsig) in &tsig.methods {
        let Some(isig) = impl_sigs.get(mname) else {
            let mut diag = DiagKind::GenericBoundViolation {
                ty: format!("impl `{trait_key} for {type_key}`"),
                bound: format!("method `{mname}`"),
                span,
                custom_message: Some(format!(
                    "impl `{trait_key} for {type_key}` is missing method `{mname}` required by trait `{trait_key}`"
                )),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            continue;
        };
        if isig.params.len() != tsig.params.len() {
            let mut diag = DiagKind::GenericBoundViolation {
                ty: format!("impl `{trait_key} for {type_key}`"),
                bound: format!("method `{mname}`"),
                span,
                custom_message: Some(format!(
                    "method `{mname}` of impl `{trait_key} for {type_key}` takes {} parameters, trait requires {}",
                    isig.params.len() - 1,
                    tsig.params.len() - 1
                )),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            continue;
        }
        // params[0] (Self) substituted to `type_key`; rest must match exactly.
        let ok = std::iter::zip(&isig.params, &tsig.params).all(|((_, at), (_, bt))| match bt {
            Type::Named(n) if n == SELF_TYPE_PARAM => {
                *at == Type::Struct(type_key.to_string(), Vec::new())
            }
            _ => *at == *bt,
        });
        if !ok {
            let mut diag = DiagKind::GenericBoundViolation {
                ty: format!("impl `{trait_key} for {type_key}`"),
                bound: format!("method `{mname}`"),
                span,
                custom_message: Some(format!(
                    "method `{mname}` signature in impl `{trait_key} for {type_key}` does not match trait `{trait_key}`"
                )),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
        }
        if isig.ret != tsig.ret {
            let mut diag = DiagKind::GenericBoundViolation {
                ty: format!("impl `{trait_key} for {type_key}`"),
                bound: format!("method `{mname}`"),
                span,
                custom_message: Some(format!(
                    "method `{mname}` return type in impl `{trait_key} for {type_key}` does not match trait `{trait_key}`"
                )),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
        }
    }

    // No extra methods beyond the trait's.
    for mname in impl_sigs.keys() {
        if !tsig.methods.contains_key(mname.as_str()) {
            let mut diag = DiagKind::GenericBoundViolation {
                ty: format!("impl `{trait_key} for {type_key}`"),
                bound: format!("method `{mname}`"),
                span,
                custom_message: Some(format!(
                    "method `{mname}` is not declared in trait `{trait_key}`",
                )),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
        }
    }

    // Coherence: at most one impl per (trait, type) pair. Report both impl
    // spans so the user can fix either side. Checked *before* registering
    // method signatures so a duplicate impl leaves no stale state in `funcs`.
    let type_key_str = type_key.to_string();
    let impl_key = (trait_key.clone(), type_key_str.clone());
    if let Some(prev) = checker.impl_table.get(&impl_key) {
        let mut diag = DiagKind::DuplicateDefinition {
            name: format!(
                "duplicate implementation of trait `{trait_key}` for type `{type_key_str}`"
            ),
            span,
            custom_message: None,
        }
        .into_raw();
        diag.span = Some(span);
        checker.errors.push(diag);
        let mut diag = DiagKind::DuplicateDefinition {
            name: format!("previous implementation of `{trait_key}` for `{type_key_str}` here"),
            span: prev.span,
            custom_message: None,
        }
        .into_raw();
        diag.span = Some(prev.span);
        checker.errors.push(diag);
        return;
    }

    // Register impl method signatures so `check_stmt_impl` (Pass 2) can
    // look them up and check bodies, and so `item.draw()` resolves.
    for (mname, isig) in &impl_sigs {
        checker
            .funcs
            .insert(format!("{type_key}.{mname}"), isig.clone());
    }

    // Record the impl so bound checking (`implements_trait`) finds it.
    let entry = checker.trait_impls.entry(trait_key.clone()).or_default();
    if !entry.contains(&type_key_str) {
        entry.push(type_key_str);
    }
    checker.impl_table.insert(
        impl_key,
        ImplEntry {
            methods: impl_sigs.clone(),
            span,
            module: module_ns.to_string(),
        },
    );
}

/// True for builtin/primitive type keys, which count as local for the orphan rule.
fn is_builtin_type_key(key: &str) -> bool {
    matches!(
        key,
        "int"
            | "float"
            | "bool"
            | "str"
            | "vec"
            | "option"
            | "result"
            | "Array"
            | "Option"
            | "Result"
    )
}

/// Result of the check pass: the public [`CheckResult`] plus the typed AST
/// view (span → resolved type) for codegen.
struct CheckerOutcome {
    result: CheckResult,
    span_types: std::collections::HashMap<SpanKey, Type>,
}

#[cfg(test)]
mod span_scope_tests {
    use super::*;

    // Two separately-parsed "modules" (offsets restart at 0, exactly like
    // the loader merging multi-file programs): the `1234` and `true`
    // initializers share span (28, 32) but have different types. A bare
    // span-keyed map collapses them and native codegen lowers one with
    // the other's type; scoped keys keep both.
    #[test]
    fn same_span_different_functions_keep_types() {
        let a = zz_frontend::parse("func _f() -> int {\n    v :=  1234\n    return v\n}\n");
        let b = zz_frontend::parse("func _g() -> bool {\n    v := true\n    return v\n}\n");
        assert!(a.errors.is_empty(), "parse a: {:?}", a.errors);
        assert!(b.errors.is_empty(), "parse b: {:?}", b.errors);
        let mut stmts = Vec::new();
        stmts.extend(a.program.stmts.iter().cloned());
        stmts.extend(b.program.stmts.iter().cloned());
        let merged = Program {
            stmts,
            span: Span::new(0, 0),
        };
        let (res, types) = check_program_typed(
            &merged,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        assert!(res.errors.is_empty(), "check: {:?}", res.errors);
        assert!(types.values().any(|t| matches!(t, Type::Int)));
        assert!(types.values().any(|t| matches!(t, Type::Bool)));
    }
}

#[cfg(test)]
mod cache_serde_tests {
    // S1 arena-scale: pub signatures must survive a JSON roundtrip exactly
    // (module check-cache stores these on disk).
    use super::*;
    use zz_types::Type;

    #[test]
    fn func_sig_roundtrips() {
        let sig = FuncSig {
            generics: vec!["T".to_string()],
            bounds: vec![("T".to_string(), vec![zz_span_ast::ast::TraitBound::Display])],
            params: vec![
                ("x".to_string(), Type::Int),
                (
                    "ys".to_string(),
                    Type::Array(Box::new(Type::Option(Box::new(Type::Named(
                        "T".to_string(),
                    ))))),
                ),
            ],
            has_default: vec![false, true],
            ret: Type::Result(Box::new(Type::Named("T".to_string())), Box::new(Type::Str)),
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        };
        let json = serde_json::to_string(&sig).expect("serialize FuncSig");
        let back: FuncSig = serde_json::from_str(&json).expect("deserialize FuncSig");
        assert_eq!(format!("{sig:?}"), format!("{back:?}"));
    }

    #[test]
    fn struct_sig_and_type_roundtrip() {
        let sig = StructSig {
            generics: vec![],
            fields: vec![
                ("x".to_string(), Type::Int),
                (
                    "f".to_string(),
                    Type::Func(vec![Type::Int], Box::new(Type::Bool)),
                ),
            ],
        };
        let json = serde_json::to_string(&sig).expect("serialize StructSig");
        let back: StructSig = serde_json::from_str(&json).expect("deserialize StructSig");
        assert_eq!(format!("{sig:?}"), format!("{back:?}"));
    }
}

/// Regression tests for #652: the checker must never `unreachable!()`/panic
/// when a statement variant reaches a collector/checker that expects a
/// different variant. These paths are defensive ("should never happen") but
/// must degrade to a recorded `RawDiag` instead of aborting the compiler.
#[cfg(test)]
mod unreachable_guard_tests {
    use super::*;
    use zz_frontend::parse;

    fn checker() -> Checker {
        Checker::new(
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        )
    }

    fn first_stmt(src: &str) -> Stmt {
        let parsed = parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        parsed
            .program
            .stmts
            .into_iter()
            .next()
            .expect("source should contain a statement")
    }

    #[test]
    fn func_name_returns_unknown_for_non_func() {
        let stmt = first_stmt("struct Point { x: int }");
        assert_eq!(Checker::func_name(&stmt), "<unknown>");
    }

    #[test]
    fn collect_func_non_func_records_error_instead_of_panicking() {
        let stmt = first_stmt("struct Point { x: int }");
        let mut c = checker();
        c.collect_func(&stmt);
        assert!(
            !c.errors.is_empty(),
            "expected collect_func to record an error, got none"
        );
        assert!(
            c.errors.iter().any(|e| e.message.contains("collect_func")),
            "expected a collect_func error, got: {:?}",
            c.errors
        );
    }

    #[test]
    fn check_func_body_non_func_records_error_instead_of_panicking() {
        let stmt = first_stmt("struct Point { x: int }");
        let mut c = checker();
        let sig = FuncSig {
            generics: vec![],
            bounds: vec![],
            params: vec![],
            has_default: vec![],
            ret: Type::Unit,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        };
        c.check_func_body(&stmt, &sig);
        assert!(
            !c.errors.is_empty(),
            "expected check_func_body to record an error, got none"
        );
        assert!(
            c.errors
                .iter()
                .any(|e| e.message.contains("check_func_body")),
            "expected a check_func_body error, got: {:?}",
            c.errors
        );
    }

    #[test]
    fn collect_struct_non_struct_records_error_instead_of_panicking() {
        let stmt = first_stmt("func f() { }");
        let mut c = checker();
        c.collect_struct(&stmt);
        assert!(
            !c.errors.is_empty(),
            "expected collect_struct to record an error, got none"
        );
        assert!(
            c.errors
                .iter()
                .any(|e| e.message.contains("collect_struct")),
            "expected a collect_struct error, got: {:?}",
            c.errors
        );
    }
}

// --- extern "C" symbol existence verification ---------------------------

/// Verify that declared `extern "C"` symbols exist in at least one linked
/// library. Only verified when `@link` libraries are declared (symbols
/// without one are user-provided and the user is responsible).
/// Requires a C toolchain; degrades to a warning when none is available.
/// Results are warnings, not errors, because a library may be provided at
/// link time through other means. Called at the end of `check_program_impl`.
fn verify_extern_symbols(checker: &mut Checker) {
    if checker.extern_symbols.is_empty() || checker.link_libs.is_empty() {
        return;
    }
    let cc = match find_cc() {
        Some(c) => c,
        None => {
            checker.errors.push(
                zz_diag_core::warning(
                    "cannot verify `extern \"C\"` symbol existence: no C compiler (cc/gcc/clang) found on PATH; symbol existence will be checked at link time",
                )
                .with_note("install a C compiler to enable check-time symbol verification"),
            );
            return;
        }
    };
    let libs_list: String = checker
        .link_libs
        .iter()
        .map(|l| format!("-l{l}"))
        .collect::<Vec<_>>()
        .join(", ");
    for (symbol, span) in checker.extern_symbols.iter() {
        if !link_symbol_ok(&cc, symbol, &checker.link_libs) {
            let mut diag = DiagKind::LinkDirectiveError {
                span: *span,
                custom_message: Some(format!(
                    "extern `extern \"C\"` symbol `{symbol}` not found when linking against {libs_list}\n\
                     hint: ensure `{symbol}` is defined in one of those libraries, or add the correct `@link`",
                )),
            }
            .into_raw();
            diag.span = Some(*span);
            checker.errors.push(diag);
        }
    }
}

/// Find a C compiler on PATH, preferring `cc`, then `gcc`, then `clang`.
fn find_cc() -> Option<String> {
    for name in ["cc", "gcc", "clang"] {
        if Command::new(name).arg("--version").output().is_ok() {
            return Some(name.to_string());
        }
    }
    None
}

/// Try to link a minimal program that references `symbol` against `libs`.
/// Returns `true` when the link succeeds (symbol exists).
fn link_symbol_ok(cc: &str, symbol: &str, libs: &[String]) -> bool {
    let tmp = match std::env::temp_dir().to_str() {
        Some(d) => d.to_string(),
        None => return false,
    };
    let src = format!("extern void *{symbol};\nint main(void) {{ return (long){symbol}; }}\n");
    let src_path = format!("{tmp}/zz_extern_check_{symbol}.c");
    let obj_path = format!("{tmp}/zz_extern_check_{symbol}.o");
    let bin_path = format!("{tmp}/zz_extern_check_{symbol}");
    // Clean any previous artifacts.
    let _ = fs::remove_file(&src_path);
    let _ = fs::remove_file(&obj_path);
    let _ = fs::remove_file(&bin_path);
    // Write the test source.
    if fs::write(&src_path, &src).is_err() {
        return false;
    }
    // Compile to an object file (checks the symbol is declared).
    let compile = Command::new(cc)
        .arg("-c")
        .arg(&src_path)
        .arg("-o")
        .arg(&obj_path)
        .output();
    let Ok(compile) = compile else {
        return false;
    };
    if !compile.status.success() {
        return false;
    }
    // Link against the specified libraries (checks the symbol exists).
    let mut link = Command::new(cc);
    link.arg(&obj_path).arg("-o").arg(&bin_path);
    for lib in libs {
        link.arg(format!("-l{lib}"));
    }
    let link = link.output();
    let Ok(link) = link else {
        return false;
    };
    link.status.success()
}

/// True when `stmt` (top-level) contains a bare identifier reference to `name`.
fn stmt_reads_state_name(stmt: &zz_frontend::ast::Stmt, name: &str) -> bool {
    match stmt {
        zz_frontend::ast::Stmt::Decl { value, .. } => expr_refers_to_name_mod(value, name),
        zz_frontend::ast::Stmt::Assign { target, value, .. } => {
            expr_refers_to_name_mod(target, name) || expr_refers_to_name_mod(value, name)
        }
        zz_frontend::ast::Stmt::CompoundAssign { target, value, .. } => {
            expr_refers_to_name_mod(target, name) || expr_refers_to_name_mod(value, name)
        }
        zz_frontend::ast::Stmt::Expr(e) => expr_refers_to_name_mod(e, name),
        zz_frontend::ast::Stmt::Return { value, .. } => value
            .as_ref()
            .is_some_and(|v| expr_refers_to_name_mod(v, name)),
        zz_frontend::ast::Stmt::Defer { expr, .. } => expr_refers_to_name_mod(expr, name),
        zz_frontend::ast::Stmt::For { body, .. } => block_reads_name_mod(body, name),
        zz_frontend::ast::Stmt::Atomic { body, .. } => block_reads_name_mod(body, name),
        _ => false,
    }
}

fn expr_refers_to_name_mod(e: &zz_frontend::ast::Expr, name: &str) -> bool {
    match e {
        zz_frontend::ast::Expr::Ident { name: n, .. } if n == name => true,
        zz_frontend::ast::Expr::Path { parts, .. } => parts.iter().any(|p| p == name),
        zz_frontend::ast::Expr::Field { obj, name: n, .. } if n == name => true,
        zz_frontend::ast::Expr::Field { obj, .. } => expr_refers_to_name_mod(obj, name),
        zz_frontend::ast::Expr::Binary { left, right, .. } => {
            expr_refers_to_name_mod(left, name) || expr_refers_to_name_mod(right, name)
        }
        zz_frontend::ast::Expr::Unary { expr, .. } => expr_refers_to_name_mod(expr, name),
        zz_frontend::ast::Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            expr_refers_to_name_mod(callee, name)
                || args.iter().any(|a| expr_refers_to_name_mod(a, name))
                || named.iter().any(|(_, v)| expr_refers_to_name_mod(v, name))
        }
        zz_frontend::ast::Expr::Closure { body, .. } => expr_refers_to_name_mod(body, name),
        zz_frontend::ast::Expr::If {
            cond, then, els, ..
        } => {
            expr_refers_to_name_mod(cond, name)
                || block_reads_name_mod(then, name)
                || els
                    .as_ref()
                    .is_some_and(|e| expr_refers_to_name_mod(e, name))
        }
        zz_frontend::ast::Expr::While { cond, body, .. } => {
            expr_refers_to_name_mod(cond, name) || block_reads_name_mod(body, name)
        }
        zz_frontend::ast::Expr::Block(b) => block_reads_name_mod(b, name),
        zz_frontend::ast::Expr::Array { elems, .. } => {
            elems.iter().any(|e| expr_refers_to_name_mod(e, name))
        }
        zz_frontend::ast::Expr::Dict { entries, .. } => entries
            .iter()
            .any(|(k, v)| expr_refers_to_name_mod(k, name) || expr_refers_to_name_mod(v, name)),
        zz_frontend::ast::Expr::Paren { expr, .. } => expr_refers_to_name_mod(expr, name),
        zz_frontend::ast::Expr::Tuple { items, .. } => {
            items.iter().any(|e| expr_refers_to_name_mod(e, name))
        }
        _ => false,
    }
}

fn block_reads_name_mod(b: &zz_frontend::ast::Block, name: &str) -> bool {
    b.stmts.iter().any(|s| stmt_reads_state_name(s, name))
}

#[cfg(test)]
mod orphan_tests {
    use super::*;
    use zz_span_ast::span::Span;

    fn checker_with_draw_trait() -> Checker {
        let mut checker = Checker::new(
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        );
        checker.traits.insert(
            "Draw".to_string(),
            TraitSig {
                methods: HashMap::new(),
                deprecated: None,
            },
        );
        checker
    }

    #[test]
    fn orphan_rejects_foreign_trait_for_foreign_type() {
        let mut checker = checker_with_draw_trait();
        // `Draw` is not in local_traits (foreign); `Circle` is not in
        // local_structs/local_enums and is not a builtin (foreign).
        check_trait_impl(
            &mut checker,
            "Circle",
            &["Draw".to_string()],
            &[],
            Span::new(0, 0),
            "",
        );
        assert!(
            checker
                .errors
                .iter()
                .any(|e| e.message.contains("orphan impl")),
            "expected an orphan error, got: {:?}",
            checker.errors
        );
    }

    #[test]
    fn orphan_allows_local_trait_for_local_type() {
        let mut checker = checker_with_draw_trait();
        checker.local_traits.insert("Draw".to_string());
        checker.local_structs.insert("Circle".to_string());
        check_trait_impl(
            &mut checker,
            "Circle",
            &["Draw".to_string()],
            &[],
            Span::new(0, 0),
            "",
        );
        assert!(
            !checker
                .errors
                .iter()
                .any(|e| e.message.contains("orphan impl")),
            "local-local impl should not be orphan, got: {:?}",
            checker.errors
        );
    }

    #[test]
    fn orphan_allows_foreign_trait_for_local_type() {
        let mut checker = checker_with_draw_trait();
        // `Draw` foreign, `Circle` local -> allowed (orphan rule targets
        // foreign-foreign only).
        checker.local_structs.insert("Circle".to_string());
        check_trait_impl(
            &mut checker,
            "Circle",
            &["Draw".to_string()],
            &[],
            Span::new(0, 0),
            "",
        );
        assert!(
            !checker
                .errors
                .iter()
                .any(|e| e.message.contains("orphan impl")),
            "foreign-trait-for-local-type should be allowed, got: {:?}",
            checker.errors
        );
    }

    #[test]
    fn orphan_allows_local_trait_for_foreign_type() {
        let mut checker = checker_with_draw_trait();
        checker.local_traits.insert("Draw".to_string());
        // `Draw` local, `Circle` foreign -> allowed.
        check_trait_impl(
            &mut checker,
            "Circle",
            &["Draw".to_string()],
            &[],
            Span::new(0, 0),
            "",
        );
        assert!(
            !checker
                .errors
                .iter()
                .any(|e| e.message.contains("orphan impl")),
            "local-trait-for-foreign-type should be allowed, got: {:?}",
            checker.errors
        );
    }

    #[test]
    fn orphan_builtin_type_counts_as_local() {
        let mut checker = checker_with_draw_trait();
        // `Draw` foreign but `int` is a builtin (local) -> allowed.
        check_trait_impl(
            &mut checker,
            "int",
            &["Draw".to_string()],
            &[],
            Span::new(0, 0),
            "",
        );
        assert!(
            !checker
                .errors
                .iter()
                .any(|e| e.message.contains("orphan impl")),
            "foreign-trait-for-builtin should be allowed, got: {:?}",
            checker.errors
        );
    }

    #[test]
    fn overlap_prevents_reregistration() {
        let mut checker = checker_with_draw_trait();
        checker.local_traits.insert("Draw".to_string());
        checker.local_structs.insert("Circle".to_string());

        // First impl registers successfully.
        check_trait_impl(
            &mut checker,
            "Circle",
            &["Draw".to_string()],
            &[],
            Span::new(0, 0),
            "mymod",
        );
        assert!(
            checker.errors.is_empty(),
            "first impl should be clean: {:?}",
            checker.errors
        );
        assert_eq!(
            checker.impl_table.len(),
            1,
            "impl_table should have one entry after first impl"
        );

        // Second impl for the same (trait, type) must be rejected and must
        // NOT overwrite the first entry in impl_table or funcs.
        check_trait_impl(
            &mut checker,
            "Circle",
            &["Draw".to_string()],
            &[],
            Span::new(0, 0),
            "mymod",
        );
        assert!(
            checker
                .errors
                .iter()
                .any(|e| e.message.contains("duplicate implementation")),
            "expected overlap error, got: {:?}",
            checker.errors
        );
        assert_eq!(
            checker.impl_table.len(),
            1,
            "impl_table should still have exactly one entry after overlap"
        );
        assert_eq!(
            checker
                .impl_table
                .get(&("Draw".to_string(), "Circle".to_string()))
                .unwrap()
                .module,
            "mymod",
            "module plumbing should record the declaring module"
        );
    }
}
