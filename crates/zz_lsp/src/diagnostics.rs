//! Recheck pipeline: parse → check → convert → publish diagnostics.

use std::collections::HashMap;
use std::sync::Arc;

use tower_lsp::lsp_types::{Diagnostic, Url};
use tower_lsp::Client;
use zz_checker::{
    check_program_with_module_ns_typed, CheckResult, CheckerConfig, LevelSet, SpanKey, Type,
};
use zz_frontend::diag::{RawDiag, Severity};

use crate::convert::{severity_to_lsp, span_to_range};
use crate::state::{GlobalState, TypedCacheEntry};

/// Module namespace used for checker import hygiene: the file stem, like
/// the loader; ownerless buffers have no namespace.
pub fn module_ns_for_path(path: Option<&std::path::Path>) -> String {
    path.and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Run the R2 task-vs-global check over an already checked document.
/// Mirrors `zz check`: only files that spawn tasks, and only when the
/// first check pass was error-free.
pub fn r2_diagnostics(
    source: &str,
    program: &zz_frontend::ast::Program,
    checked: &CheckResult,
    span_types: &HashMap<SpanKey, Type>,
    existing: &[RawDiag],
) -> Vec<RawDiag> {
    if !source.contains("task.spawn") || existing.iter().any(|d| d.severity == Severity::Error) {
        return Vec::new();
    }
    let tp = zz_hir::TypedProgram {
        program: program.clone(),
        types: span_types.clone(),
        bindings: checked.bindings.clone(),
        funcs: checked.funcs.clone(),
        structs: checked.structs.clone(),
        pub_structs: checked.pub_structs.clone(),
        enums: checked.enums.clone(),
        traits: checked.traits.clone(),
        trait_impls: checked.trait_impls.clone(),
        try_converts: checked.try_converts.clone(),
        resolutions: checked.resolutions.clone(),
        module_origins: HashMap::new(),
        symbol_map: checked.symbol_map.clone(),
        source_locations: HashMap::new(),
    };
    let cg = zz_hir::callgraph::build_callgraph(&tp);
    let mut diags = Vec::new();
    zz_hir::callgraph::check_r2_globals_vs_tasks(&tp, &cg, &mut diags);
    diags
}

/// Re-check a single file and publish diagnostics to the editor.
///
/// Uses `spawn_blocking` for CPU-bound parsing/checking so the async event
/// loop is never blocked. An atomic sequence counter acts as a debounce:
/// if the sequence changes between spawning and completion, the results
/// are silently discarded (a newer change is pending).
pub async fn recheck_and_publish(state: Arc<GlobalState>, client: &Client, uri: Url) {
    let seq = state.bump_sequence();

    // Snapshot what we need for the blocking closure.
    let (source, parse_errors, program, hash, cached) = match state.documents.get(&uri) {
        Some(doc) => {
            let source = doc.source.clone();
            let hash = crate::state::content_hash(&source);
            let seed = state.seed_version();
            let fresh = !crate::state::needs_recheck(
                doc.last_checked_hash,
                doc.last_seed_version,
                hash,
                seed,
                doc.check_result.is_some(),
            );
            (
                source,
                doc.parse_errors.clone(),
                doc.program.clone(),
                hash,
                fresh.then(|| doc.last_diagnostics.clone()),
            )
        }
        None => return,
    };
    // Filesystem path for project-dependency harvest (`zz add` packages):
    // non-file URIs (untitled buffers) skip dep seeding, everything else
    // still applies. Computed before the fast path so the typed-cache
    // lookup below can use it.
    let doc_path = uri.to_file_path().ok();
    let module_ns = module_ns_for_path(doc_path.as_deref());
    // Incremental fast path: identical text over an identical seed —
    // republish the last result instead of re-running the checker
    // (save-without-changes, duplicate notifications, untouched
    // dependents in a fan-out).
    if let Some(diagnostics) = cached {
        // Restore authoritative span types for hover/completion without
        // re-running the checker when a persisted typed result exists
        // for this file with identical content and seed.
        if let Some(path) = &doc_path {
            if let Some(entry) = state.typed_get(path) {
                if entry.content_hash == hash && entry.seed_version == state.seed_version() {
                    if let Some(mut doc) = state.documents.get_mut(&uri) {
                        doc.span_types = Some(entry.types.clone());
                    }
                }
            }
        }
        client.publish_diagnostics(uri, diagnostics, None).await;
        return;
    }
    // Seed from this document's own imports (full namespaces plus
    // selective/wildcard bare names), mirroring the loader — raw
    // `stdlib_funcs()` only carries `std.*` keys, so unseeded checks
    // reported `undefined variable 'PI'` + `unused import 'PI'` on valid
    // selective files (#256) and starved `math.` completion (#257).
    let seed = program
        .as_ref()
        .map(|p| state.checker_seed_for_path(p, doc_path.as_deref()))
        .unwrap_or_else(|| state.checker_seed());
    let (init_bindings, init_funcs, init_structs, init_aliases, init_enums) = seed;
    // Snapshot the visible bindings for completion/hover: the check result
    // only carries the file's own lets, but seeded dep/workspace globals
    // (`lib.pi`) must complete too.
    let seed_bindings = init_bindings.clone();

    let client_clone = client.clone();
    let state_clone = state.clone();
    let uri_clone = uri.clone();

    // Run check on the blocking threadpool.
    let result = tokio::task::spawn_blocking(move || {
        // Debounce: skip if a newer change arrived.
        let current = state_clone.current_sequence();
        if current != seq {
            return None;
        }

        let program = program?;
        let (checked, span_types) = check_program_with_module_ns_typed(
            &program,
            init_bindings,
            init_funcs,
            init_structs,
            init_aliases,
            init_enums,
            HashMap::new(),
            HashMap::new(),
            &module_ns,
            &[],
            LevelSet::default(),
            CheckerConfig {
                needs_span_types: true,
                ..Default::default()
            },
        );
        Some((checked, span_types))
    })
    .await;

    let Ok(result) = result else {
        return;
    };

    // Another debounce check after await.
    if state.current_sequence() != seq {
        return;
    }

    let Some((checked, span_types)) = result else {
        // Stale. Publish only parse errors (if any).
        if !parse_errors.is_empty() {
            let diags: Vec<Diagnostic> = parse_errors
                .iter()
                .filter(|e| e.span.is_some())
                .map(|raw| convert_diagnostic(&source, raw))
                .collect();
            client_clone
                .publish_diagnostics(uri_clone, diags, None)
                .await;
        }
        return;
    };

    // Combine parse errors + unknown-import errors + checker
    // diagnostics. Unknown `std` imports never reach the checker (it
    // checks seeded tables), so they are surfaced here to match
    // `zz check` (#264: the server used to stay silent on them).
    let mut all_errors = parse_errors;
    let program = state
        .documents
        .get(&uri_clone)
        .and_then(|doc| doc.program.clone());
    if let Some(program) = &program {
        all_errors.extend(crate::import_seed::unknown_import_diags(program));
    }
    all_errors.extend(checked.errors.clone());
    if let Some(program) = &program {
        all_errors.extend(r2_diagnostics(
            &source,
            program,
            &checked,
            &span_types,
            &all_errors,
        ));
    }

    let diagnostics: Vec<Diagnostic> = all_errors
        .iter()
        .filter(|e| e.span.is_some())
        .map(|raw| convert_diagnostic(&source, raw))
        .collect();

    // Persist a typed cache entry so the open-file fast path can restore
    // span_types without re-running the checker on unchanged saves.
    if let Some(path) = &doc_path {
        state.typed_insert(
            path.clone(),
            TypedCacheEntry {
                content_hash: hash,
                seed_version: state.seed_version(),
                interface_hash: crate::state::interface_hash_from_check_result(&checked),
                types: span_types.clone(),
                resolutions: checked.resolutions.clone(),
                diags: all_errors,
            },
        );
    }

    // Persist the CheckResult and span_types in the document for hover /
    // go-to-definition.
    if let Some(mut doc) = state.documents.get_mut(&uri) {
        doc.check_result = Some(checked.clone());
        doc.span_types = Some(span_types);
        doc.seed_bindings = Some(seed_bindings);
    }

    // Absorb new results into global seed.
    state.absorb_result(&uri, &checked);

    // Remember this result for skip decisions: identical text over an
    // identical seed republishes verbatim. Seed read post-absorb so any
    // later absorb (including our own dependents' follow-ups) correctly
    // invalidates.
    if let Some(mut doc) = state.documents.get_mut(&uri_clone) {
        doc.last_checked_hash = Some(hash);
        doc.last_seed_version = Some(state.seed_version());
        doc.last_diagnostics = diagnostics.clone();
    }

    client_clone
        .publish_diagnostics(uri_clone, diagnostics, None)
        .await;
}

/// Convert a single ZZ `RawDiag` to an LSP `Diagnostic`.
///
/// Stashes the full `RawDiag` as JSON in `Diagnostic.data` so that
/// `textDocument/codeAction` can retrieve fixit info without re-checking.
pub(crate) fn convert_diagnostic(source: &str, raw: &zz_frontend::diag::RawDiag) -> Diagnostic {
    let span = raw
        .span
        .expect("caller must filter None spans before calling");
    let range = span_to_range(source, span);
    let severity = severity_to_lsp(raw.severity);

    // Serialize the entire RawDiag for code actions to extract later.
    let data = serde_json::to_value(raw).ok();

    Diagnostic {
        range,
        severity: Some(severity),
        code: None,
        code_description: None,
        source: Some("zz".to_string()),
        message: raw.message.clone(),
        related_information: None,
        tags: None,
        data,
    }
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::GlobalState;
    use std::sync::Arc;
    use tower_lsp::lsp_types::{DiagnosticSeverity, Url};
    use zz_frontend::diag::{FixIt, FixSafety, RawDiag, Severity};
    use zz_frontend::span::Span;

    fn make_state() -> Arc<GlobalState> {
        Arc::new(GlobalState::new())
    }

    #[test]
    fn convert_diagnostic_basic_error() {
        let raw = RawDiag {
            severity: Severity::Error,
            code: None,
            message: "unexpected token".to_string(),
            span: Some(Span::new(0, 5)),
            notes: vec![],
            fixits: vec![],
            secondary: Vec::new(),
        };
        let diag = convert_diagnostic("hello", &raw);
        assert_eq!(diag.range.start.line, 0);
        assert_eq!(diag.range.start.character, 0);
        assert_eq!(diag.range.end.character, 5);
        assert_eq!(diag.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(diag.source.as_deref(), Some("zz"));
        assert_eq!(diag.message, "unexpected token");
    }

    #[test]
    fn convert_diagnostic_with_fixit_data() {
        let raw = RawDiag {
            severity: Severity::Warning,
            code: None,
            message: "unused variable".to_string(),
            span: Some(Span::new(4, 5)),
            notes: vec!["consider removing".to_string()],
            fixits: vec![FixIt {
                span: Span::new(4, 5),
                replacement: String::new(),
                message: "remove variable".to_string(),
                safety: FixSafety::Safe,
                alternatives: vec![],
            }],
            secondary: Vec::new(),
        };
        let diag = convert_diagnostic("x := 1", &raw);
        assert_eq!(diag.severity, Some(DiagnosticSeverity::WARNING));
        // Data should contain the serialized RawDiag.
        let data = diag.data.as_ref().expect("should have data");
        let deserialized: RawDiag = serde_json::from_value(data.clone()).unwrap();
        assert_eq!(deserialized.fixits.len(), 1);
        assert_eq!(deserialized.fixits[0].message, "remove variable");
    }

    #[test]
    fn convert_diagnostic_multiline_range() {
        // Source: "ab\ncd\ndef" = bytes [0..9)
        // Span [2, 8) covers from '\n' (byte 2) to 'f' (byte 7, exclusive of 8)
        let raw = RawDiag {
            severity: Severity::Error,
            code: None,
            message: "type mismatch".to_string(),
            span: Some(Span::new(2, 8)),
            notes: vec![],
            fixits: vec![],
            secondary: Vec::new(),
        };
        let diag = convert_diagnostic("ab\ncd\ndef", &raw);
        // byte 2 is '\n' on line 0 → Position(0, 2)
        assert_eq!(diag.range.start.line, 0);
        assert_eq!(diag.range.start.character, 2);
        // byte 8 is past 'f' on line 2 → Position(2, 2)
        assert_eq!(diag.range.end.line, 2);
        assert_eq!(diag.range.end.character, 2);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recheck_publishes_diagnostics() {
        let state = make_state();
        let uri: Url = "file:///test.zz".parse().unwrap();
        let src = "x := 1\n";
        state.update_document(uri.clone(), 1, src.to_string());

        // We can't easily test the full async pipeline without a mock client,
        // but we can verify the state is set up correctly after the snapshot.
        let (source, parse_errors, program) = match state.documents.get(&uri) {
            Some(doc) => (
                doc.source.clone(),
                doc.parse_errors.clone(),
                doc.program.clone(),
            ),
            None => panic!("doc should exist"),
        };
        assert_eq!(source, src);
        assert!(parse_errors.is_empty());
        assert!(program.is_some());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn recheck_stale_doc_returns_none() {
        let state = make_state();
        let uri: Url = "file:///test.zz".parse().unwrap();
        // Don't insert any document — simulates a race where the doc was closed.
        let result = match state.documents.get(&uri) {
            Some(doc) => {
                let _parse_errors = doc.parse_errors.clone();
                let _program = doc.program.clone();
                true
            }
            None => false,
        };
        assert!(!result, "doc should not exist");
    }

    #[test]
    fn convert_diagnostic_severity_help_maps_to_hint() {
        let raw = RawDiag {
            severity: Severity::Help,
            code: None,
            message: "try this".to_string(),
            span: Some(Span::new(0, 3)),
            notes: vec![],
            fixits: vec![],
            secondary: Vec::new(),
        };
        let diag = convert_diagnostic("abc", &raw);
        assert_eq!(diag.severity, Some(DiagnosticSeverity::HINT));
    }
}
