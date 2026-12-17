//! In-memory document buffers and accumulated checker context.
//!
//! Each `DocumentState` tracks which top-level definitions (functions,
//! structs, globals) it contributes to the global checker seed via
//! `FileDefs`. When a file is updated or closed, removed symbols are
//! pruned from the global seed to prevent stale type information.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::convert::LineIndex;
use crate::cross_file::ModuleIndex;
use dashmap::DashMap;
use tower_lsp::lsp_types::{Diagnostic, Url};
use zz_checker::{AliasSig, CheckResult, EnumSig, FuncSig, Resolutions, SpanKey, StructSig, Type};
use zz_frontend::ast::Program;
use zz_frontend::diag::RawDiag;
use zz_stdlib::stdlib_funcs;

// ── Incremental-check helpers ────────────────────────────────────────────

/// Stable content hash for skip decisions (non-crypto, in-process only).
pub fn content_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Does this file need a full `check_program` run? Skips only when a
/// previous result exists for identical text *and* an identical seed —
/// dependents with unchanged text still recheck after their seed moves.
pub fn needs_recheck(
    last_hash: Option<u64>,
    last_seed: Option<u32>,
    hash: u64,
    seed: u32,
    has_result: bool,
) -> bool {
    if !has_result {
        return true;
    }
    last_hash != Some(hash) || last_seed != Some(seed)
}

// ── Per-file definition tracking ─────────────────────────────────────────

/// Cached project-check result per file: content hash,
/// published diagnostics.
pub type ProjectCheckEntry = (u64, Vec<Diagnostic>);

/// Persisted per-module typed result for the LSP cache. Keyed by file path;
/// a hit requires both the content hash and the seed version to match, so
/// a dependency signature edit (which bumps the seed) invalidates while a
/// body-only edit of this file does not change its interface.
#[derive(Debug, Clone)]
pub struct TypedCacheEntry {
    /// Content hash of the source at the time of this entry.
    pub content_hash: u64,
    /// Seed version at the time of this entry: any dependency change bumps
    /// the global seed, invalidating importers.
    pub seed_version: u32,
    /// Hash of the module's exported surface (pub funcs/structs/enums/
    /// aliases/traits/bindings). Changes only on signature edits.
    pub interface_hash: String,
    /// Resolved span keyed types from `check_program_typed`.
    pub types: HashMap<SpanKey, Type>,
    /// Per-node resolution decisions from the checker.
    pub resolutions: Resolutions,
    /// Checker diagnostics produced on the generating run.
    pub diags: Vec<RawDiag>,
}

/// Hash a module's exported surface for interface-change detection.
pub(crate) fn interface_hash_from_check_result(checked: &CheckResult) -> String {
    let mut entries: Vec<String> = Vec::new();
    for (name, sig) in &checked.pub_funcs {
        entries.push(format!("F {name} = {sig:?}"));
    }
    for (name, sig) in &checked.pub_structs {
        entries.push(format!("S {name} = {sig:?}"));
    }
    for (name, sig) in &checked.pub_enums {
        entries.push(format!("E {name} = {sig:?}"));
    }
    for (name, sig) in &checked.pub_aliases {
        entries.push(format!("A {name} = {sig:?}"));
    }
    for (name, sig) in &checked.pub_traits {
        entries.push(format!("T {name} = {sig:?}"));
    }
    for (name, ty) in &checked.pub_bindings {
        entries.push(format!("B {name} = {ty:?}"));
    }
    entries.sort();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for e in &entries {
        e.hash(&mut h);
    }
    format!("{:x}", h.finish())
}

/// Names of top-level definitions that a single file contributes to the
/// global checker seed. Used to prune stale symbols on edit/close.
#[derive(Debug, Clone, Default)]
pub struct FileDefs {
    pub bindings: Vec<String>,
    pub funcs: Vec<String>,
    pub structs: Vec<String>,
    pub aliases: Vec<String>,
    pub enums: Vec<String>,
}

impl FileDefs {
    /// Extract top-level definition names from a `CheckResult`.
    pub fn from_check_result(cr: &CheckResult) -> Self {
        Self {
            bindings: cr.bindings.keys().cloned().collect(),
            funcs: cr.funcs.keys().cloned().collect(),
            structs: cr.structs.keys().cloned().collect(),
            aliases: cr.aliases.keys().cloned().collect(),
            enums: cr.enums.keys().cloned().collect(),
        }
    }

    /// Is this empty (file defines nothing)?
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
            && self.funcs.is_empty()
            && self.structs.is_empty()
            && self.aliases.is_empty()
            && self.enums.is_empty()
    }
}

// ── Per-file state ───────────────────────────────────────────────────────

/// Per-file state held in memory.
#[derive(Clone)]
pub struct DocumentState {
    pub uri: Url,
    pub version: i32,
    pub source: String,
    pub parse_errors: Vec<RawDiag>,
    pub program: Option<Program>,
    /// Checker output from the last successful type-check of this file.
    pub check_result: Option<CheckResult>,
    /// Span-keyed resolved types from `check_program_typed`, used for
    /// expression type-on-hover (`TypedProgram::type_at`).
    pub span_types: Option<std::collections::HashMap<SpanKey, Type>>,
    /// Seed bindings visible to the last check (dep + workspace globals).
    /// `CheckResult.bindings` carries only the file's own lets by design,
    /// so hover/completion read seeded globals from here instead.
    pub seed_bindings: Option<HashMap<String, Type>>,
    /// Top-level definitions this file contributes to the global seed.
    pub file_defs: Option<FileDefs>,
    /// Precomputed line-start index for O(log n) position conversion.
    pub line_index: LineIndex,
    /// Content hash of the source at the last full check (skip identical
    /// rechecks: save-without-changes, duplicate notifications).
    pub last_checked_hash: Option<u64>,
    /// Seed version at the last full check: a dependent whose own text
    /// is unchanged must still recheck when the seed moved under it.
    pub last_seed_version: Option<u32>,
    /// Diagnostics published by the last full check, republished verbatim
    /// on a skip (no re-derive divergence).
    pub last_diagnostics: Vec<Diagnostic>,
}

// ── Global state ─────────────────────────────────────────────────────────

/// Global LSP state shared across all request handlers.
pub struct GlobalState {
    /// Open document buffers keyed by URI.
    pub documents: DashMap<Url, DocumentState>,
    /// Accumulated bindings from all successfully checked files.
    pub bindings: std::sync::RwLock<HashMap<String, Type>>,
    /// Accumulated function signatures (stdlib + user modules).
    pub funcs: std::sync::RwLock<HashMap<String, FuncSig>>,
    /// Accumulated struct definitions.
    pub structs: std::sync::RwLock<HashMap<String, StructSig>>,
    /// Accumulated type alias definitions.
    pub aliases: std::sync::RwLock<HashMap<String, AliasSig>>,
    /// Accumulated user enum definitions.
    pub enums: std::sync::RwLock<HashMap<String, EnumSig>>,
    /// Workspace root path.
    pub root: std::sync::RwLock<Option<PathBuf>>,
    /// Change sequence counter for debounce.
    pub sequence: AtomicU32,
    /// Cross-file module index for workspace-wide navigation.
    pub module_index: std::sync::RwLock<ModuleIndex>,
    /// Whether workspace scan has completed (lazy scan).
    pub workspace_scanned: AtomicBool,
    /// Whether the client applies file-creating workspace edits
    /// (`documentChanges` + `create` resource op): gates move-to-file.
    pub create_supported: AtomicBool,
    /// Files that need re-checking after a dependency changes.
    /// Maps file URI → list of dependent URIs that import it.
    pub dependents: DashMap<Url, Vec<Url>>,
    /// Monotonic seed revision, bumped by every absorb/prune: lets a
    /// recheck tell "my text is identical but the world moved" (stale
    /// dependent) from "nothing changed" (skip the checker entirely).
    pub seed_version: AtomicU32,
    /// Project-check result cache: file path → (content hash, seed
    /// version, published diagnostics). Consecutive `zz.checkProject`
    /// runs only pay for changed files.
    pub project_cache:
        std::sync::RwLock<std::collections::HashMap<std::path::PathBuf, ProjectCheckEntry>>,
    /// Persisted per-module typed results: file path → TypedCacheEntry.
    /// Serves inlay hints / completion / hover without re-running the
    /// checker when content + interface hash are unchanged.
    pub typed_cache:
        std::sync::RwLock<std::collections::HashMap<std::path::PathBuf, TypedCacheEntry>>,
    /// Harvested project-dependency signatures per project root
    /// (`zz add` packages: `import table` + `table.` members). Refreshed
    /// when dep sources change; see [`crate::deps`].
    pub dep_cache:
        std::sync::RwLock<std::collections::HashMap<std::path::PathBuf, crate::deps::CachedDeps>>,
    /// Harvested workspace-file signatures per (file, namespace).
    /// Covers relative/project imports (`import math_utils.lib`);
    /// see [`crate::deps::ws_seed_for_file`].
    pub ws_cache: std::sync::RwLock<
        std::collections::HashMap<(std::path::PathBuf, String), crate::deps::WsCacheEntry>,
    >,
}

impl Default for GlobalState {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalState {
    /// Create a new global state seeded with stdlib signatures.
    pub fn new() -> Self {
        Self {
            documents: DashMap::new(),
            bindings: std::sync::RwLock::new(HashMap::new()),
            funcs: std::sync::RwLock::new(stdlib_funcs()),
            structs: std::sync::RwLock::new(HashMap::new()),
            aliases: std::sync::RwLock::new(HashMap::new()),
            enums: std::sync::RwLock::new(HashMap::new()),
            root: std::sync::RwLock::new(None),
            sequence: AtomicU32::new(0),
            module_index: std::sync::RwLock::new(ModuleIndex::default()),
            create_supported: AtomicBool::new(false),
            workspace_scanned: AtomicBool::new(false),
            dependents: DashMap::new(),
            seed_version: AtomicU32::new(0),
            project_cache: std::sync::RwLock::new(std::collections::HashMap::new()),
            typed_cache: std::sync::RwLock::new(std::collections::HashMap::new()),
            dep_cache: std::sync::RwLock::new(std::collections::HashMap::new()),
            ws_cache: std::sync::RwLock::new(std::collections::HashMap::new()),
        }
    }

    /// Bump the change counter and return the new value.
    pub fn bump_sequence(&self) -> u32 {
        self.sequence.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Read the current sequence value.
    pub fn current_sequence(&self) -> u32 {
        self.sequence.load(Ordering::SeqCst)
    }

    /// Read the current seed revision.
    pub fn seed_version(&self) -> u32 {
        self.seed_version.load(Ordering::SeqCst)
    }

    /// Open or update a document buffer.
    ///
    /// Returns the old `FileDefs` (if any) that should be pruned from the
    /// global seed before the new check results are absorbed.
    pub fn update_document(&self, uri: Url, version: i32, text: String) -> (u32, Option<FileDefs>) {
        // Extract old defs before replacing the document.
        let old_defs = self
            .documents
            .get(&uri)
            .and_then(|doc| doc.file_defs.clone());

        let parsed = zz_frontend::parse(&text);
        let line_index = LineIndex::new(&text);
        let doc = DocumentState {
            uri: uri.clone(),
            version,
            source: text,
            parse_errors: parsed.errors,
            program: Some(parsed.program),
            check_result: None,
            span_types: None,
            seed_bindings: None,
            file_defs: None,
            line_index,
            last_checked_hash: None,
            last_seed_version: None,
            last_diagnostics: Vec::new(),
        };
        self.documents.insert(uri, doc);
        (self.bump_sequence(), old_defs)
    }

    /// Remove a document from the open buffers.
    ///
    /// Returns the `FileDefs` that should be pruned from the global seed.
    pub fn remove_document(&self, uri: &Url) -> Option<FileDefs> {
        self.documents
            .remove(uri)
            .and_then(|(_, doc)| doc.file_defs)
    }

    /// Produce the checker seed from accumulated definitions.
    ///
    /// Funcs are extended with this program's own imports (full namespaces,
    /// selective/wildcard bare names), mirroring the loader — without it a
    /// document's selective names resolve nowhere (#256) and `math.` member
    /// completion finds zero keys (#257).
    #[allow(clippy::type_complexity)]
    pub fn checker_seed(
        &self,
    ) -> (
        HashMap<String, Type>,
        HashMap<String, FuncSig>,
        HashMap<String, StructSig>,
        HashMap<String, AliasSig>,
        HashMap<String, EnumSig>,
    ) {
        (
            self.bindings.read().unwrap().clone(),
            self.funcs.read().unwrap().clone(),
            self.structs.read().unwrap().clone(),
            self.aliases.read().unwrap().clone(),
            self.enums.read().unwrap().clone(),
        )
    }

    /// Produce the checker seed for one program: the global seed with the
    /// program's own std imports applied (see [`crate::import_seed`]).
    #[allow(clippy::type_complexity)]
    pub fn checker_seed_for(
        &self,
        program: &Program,
    ) -> (
        HashMap<String, Type>,
        HashMap<String, FuncSig>,
        HashMap<String, StructSig>,
        HashMap<String, AliasSig>,
        HashMap<String, EnumSig>,
    ) {
        self.checker_seed_for_path(program, None)
    }

    /// Produce the checker seed for one program living at `doc_path`: the
    /// global seed plus harvested project dependencies (`zz add` packages,
    /// see [`crate::deps`]) plus the program's own imports.
    #[allow(clippy::type_complexity)]
    pub fn checker_seed_for_path(
        &self,
        program: &Program,
        doc_path: Option<&std::path::Path>,
    ) -> (
        HashMap<String, Type>,
        HashMap<String, FuncSig>,
        HashMap<String, StructSig>,
        HashMap<String, AliasSig>,
        HashMap<String, EnumSig>,
    ) {
        let (mut bindings, mut funcs, mut structs, mut aliases, mut enums) = self.checker_seed();
        if let Some(path) = doc_path {
            if let Some(root) = crate::deps::find_project_root(path) {
                let base = self.funcs.read().unwrap().clone();
                let mut cache = self.dep_cache.write().unwrap();
                let dep = crate::deps::dep_seed_for_root(&root, &base, &mut cache);
                if !dep.is_empty() {
                    funcs.extend(dep.funcs);
                    structs.extend(dep.structs);
                    aliases.extend(dep.aliases);
                    enums.extend(dep.enums);
                    bindings.extend(dep.bindings);
                }
            }
        }
        // Workspace files: every non-`std` import resolves importer-
        // relative like the loader (`import math_utils.lib` beside
        // `main.zz` → `math_utils/lib.zz`), and its `pub` items seed
        // the namespace — so `lib.` members, selective lists and
        // diagnostics all agree with `zz check`.
        if let Some(path) = doc_path {
            if let Some(dir) = path.parent() {
                let root = crate::deps::find_project_root(path);
                let base = self.funcs.read().unwrap().clone();
                for stmt in &program.stmts {
                    let zz_frontend::ast::Stmt::Import {
                        path: ip, alias, ..
                    } = stmt
                    else {
                        continue;
                    };
                    if ip.first().map(String::as_str) == Some("std") || ip.is_empty() {
                        continue;
                    }
                    let Some(file) = crate::deps::resolve_local_import(dir, ip) else {
                        continue;
                    };
                    // Wire the dependency graph: resolving an import means
                    // this document observes that file (drives save/watch
                    // fan-out in BFS order).
                    if let (Ok(dep_uri), Ok(doc_uri)) =
                        (Url::from_file_path(&file), Url::from_file_path(path))
                    {
                        self.record_dependency(dep_uri, doc_uri);
                    }
                    let ns = alias
                        .clone()
                        .or_else(|| file.file_stem().map(|x| x.to_string_lossy().into_owned()))
                        .unwrap_or_default();
                    if ns.is_empty() {
                        continue;
                    }
                    let mut ws = self.ws_cache.write().unwrap();
                    let harvested =
                        crate::deps::ws_seed_for_file(&file, &ns, root.as_deref(), &base, &mut ws);
                    funcs.extend(harvested.funcs);
                    structs.extend(harvested.structs);
                    aliases.extend(harvested.aliases);
                    enums.extend(harvested.enums);
                    bindings.extend(harvested.bindings);
                }
            }
        }
        let seeded = crate::import_seed::seeded_tables_with_deps(
            program,
            &crate::import_seed::SeededTables {
                funcs,
                structs,
                aliases,
                enums,
                bindings: bindings.clone(),
            },
        );
        (
            seeded.bindings,
            seeded.funcs,
            seeded.structs,
            seeded.aliases,
            seeded.enums,
        )
    }

    /// Remove a file's definitions from the global seed.
    pub fn prune_defs(&self, defs: &FileDefs) {
        self.seed_version.fetch_add(1, Ordering::SeqCst);
        if !defs.bindings.is_empty() {
            let mut bindings = self.bindings.write().unwrap();
            for name in &defs.bindings {
                bindings.remove(name);
            }
        }
        if !defs.funcs.is_empty() {
            let mut funcs = self.funcs.write().unwrap();
            for name in &defs.funcs {
                funcs.remove(name);
            }
        }
        if !defs.structs.is_empty() {
            let mut structs = self.structs.write().unwrap();
            for name in &defs.structs {
                structs.remove(name);
            }
        }
        if !defs.aliases.is_empty() {
            let mut aliases = self.aliases.write().unwrap();
            for name in &defs.aliases {
                aliases.remove(name);
            }
        }
        if !defs.enums.is_empty() {
            let mut enums = self.enums.write().unwrap();
            for name in &defs.enums {
                enums.remove(name);
            }
        }
    }

    /// Merge checker results back into the accumulated seed and store
    /// the file's contribution metadata for future pruning.
    pub fn absorb_result(&self, uri: &Url, result: &CheckResult) {
        self.seed_version.fetch_add(1, Ordering::SeqCst);
        // Store file_defs for future pruning.
        let file_defs = FileDefs::from_check_result(result);
        if !file_defs.is_empty() {
            if let Some(mut doc) = self.documents.get_mut(uri) {
                doc.file_defs = Some(file_defs);
            }
        }

        // Merge into global seed.
        self.bindings
            .write()
            .unwrap()
            .extend(result.bindings.clone());
        self.funcs.write().unwrap().extend(result.funcs.clone());
        self.structs.write().unwrap().extend(result.structs.clone());
        self.aliases.write().unwrap().extend(result.aliases.clone());
        self.enums.write().unwrap().extend(result.enums.clone());
    }

    /// Read a persisted typed cache entry for `path`.
    pub fn typed_get(&self, path: &std::path::Path) -> Option<TypedCacheEntry> {
        self.typed_cache.read().unwrap().get(path).cloned()
    }

    /// Persist a typed cache entry for `path`.
    pub fn typed_insert(&self, path: std::path::PathBuf, entry: TypedCacheEntry) {
        self.typed_cache.write().unwrap().insert(path, entry);
    }

    /// Remove entries for files that no longer exist in the tree.
    pub fn typed_prune(&self, live: &[std::path::PathBuf]) {
        let mut cache = self.typed_cache.write().unwrap();
        cache.retain(|p, _| live.contains(p));
    }

    /// Set the workspace root.
    pub fn set_root(&self, root: PathBuf) {
        *self.root.write().unwrap() = Some(root);
    }

    /// Scan the workspace synchronously (used internally).
    fn scan_workspace_sync(&self) {
        let root = match self.root.read().unwrap().clone() {
            Some(r) => r,
            None => return,
        };

        let files = crate::cross_file::scan_for_zz_files(&root);
        let mut index = self.module_index.write().unwrap();
        index.module_to_uri.clear();
        index.uri_to_module.clear();
        index.entries.clear();

        for file_path in &files {
            let uri = match Url::from_file_path(file_path) {
                Ok(u) => u,
                Err(_) => continue,
            };
            let module_path = match crate::cross_file::module_path_for_file(file_path, &root) {
                Some(p) => p,
                None => continue,
            };
            let source = match std::fs::read_to_string(file_path) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let entry =
                crate::cross_file::parse_file_entry(uri.clone(), source, module_path.clone());
            index.module_to_uri.insert(module_path.clone(), uri.clone());
            index.uri_to_module.insert(uri.clone(), module_path);
            index.entries.insert(uri, entry);
        }
        self.workspace_scanned.store(true, Ordering::SeqCst);
    }

    /// Scan workspace asynchronously — spawn blocking work, return immediately.
    /// The caller can continue serving requests while the scan runs in background.
    pub fn scan_workspace_async(&self) {
        if self.root.read().unwrap().is_none() {
            return;
        }
        // Quick check: already scanned?
        if self.workspace_scanned.load(Ordering::SeqCst) {
            return;
        }
        // Mark as scanned to prevent duplicate scans.
        self.workspace_scanned.store(true, Ordering::SeqCst);

        log::info!("scanning workspace...");
        self.scan_workspace_sync();
        let count = self.module_index.read().unwrap().entries.len();
        log::info!("workspace scan complete: {count} file(s) indexed");
    }

    /// Record that `dependent` imports from `dependency_uri`.
    ///
    /// Wired automatically from resolved local imports during seed
    /// computation (previously the graph was write-only in production:
    /// only tests fed it, so save/watch fan-out never fired). Deduped
    /// and self-edge guarded — seed computation runs per recheck.
    pub fn record_dependency(&self, dependency_uri: Url, dependent: Url) {
        if dependency_uri == dependent {
            return;
        }
        let mut entry = self
            .dependents
            .entry(dependency_uri)
            .or_insert_with(Vec::new);
        if !entry.contains(&dependent) {
            entry.push(dependent);
        }
    }

    /// Get all files that depend on the given URI.
    pub fn get_dependents(&self, uri: &Url) -> Vec<Url> {
        self.dependents
            .get(uri)
            .map(|v| v.value().clone())
            .unwrap_or_default()
    }

    /// Every transitive dependent in breadth-first order (cycle-safe).
    /// BFS order doubles as check order: each file rechecks after the
    /// dependency it observes already absorbed its fresh result.
    pub fn transitive_dependents(&self, uri: &Url) -> Vec<Url> {
        let mut seen = std::collections::HashSet::new();
        seen.insert(uri.clone());
        let mut out = Vec::new();
        let mut queue = std::collections::VecDeque::from([uri.clone()]);
        while let Some(current) = queue.pop_front() {
            for dependent in self.get_dependents(&current) {
                if seen.insert(dependent.clone()) {
                    out.push(dependent.clone());
                    queue.push_back(dependent);
                }
            }
        }
        out
    }
}

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use zz_checker::check_program;
    use zz_frontend::parse;

    fn make_state() -> GlobalState {
        GlobalState::new()
    }

    #[test]
    fn file_defs_from_check_result() {
        let source = "x := 10\nfunc add(a: int, b: int) -> int { return a + b }\nstruct Point { x: int, y: int }\n";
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
        let defs = FileDefs::from_check_result(&cr);
        assert!(defs.bindings.contains(&"x".to_string()));
        assert!(defs.funcs.contains(&"add".to_string()));
        assert!(defs.structs.contains(&"Point".to_string()));
    }

    #[test]
    fn prune_defs_removes_symbols() {
        let state = make_state();
        // Seed some symbols.
        {
            let mut bindings = state.bindings.write().unwrap();
            bindings.insert("x".to_string(), Type::Int);
            bindings.insert("y".to_string(), Type::Int);
        }
        {
            let mut funcs = state.funcs.write().unwrap();
            funcs.insert(
                "add".to_string(),
                FuncSig {
                    is_extern: false,
                    readonly: false,
                    extern_c_symbol: None,
                    generics: vec![],
                    bounds: Vec::new(),
                    params: vec![],
                    has_default: vec![],
                    ret: Type::Unit,
                },
            );
        }
        // Prune x and add.
        let defs = FileDefs {
            bindings: vec!["x".to_string()],
            funcs: vec!["add".to_string()],
            structs: vec![],
            aliases: vec![],
            enums: vec![],
        };
        state.prune_defs(&defs);
        // x should be gone, y should remain.
        assert!(!state.bindings.read().unwrap().contains_key("x"));
        assert!(state.bindings.read().unwrap().contains_key("y"));
        // add should be gone.
        assert!(!state.funcs.read().unwrap().contains_key("add"));
    }

    #[test]
    fn update_document_returns_old_defs() {
        let state = make_state();
        let uri: Url = "file:///test.zz".parse().unwrap();

        // First insert — no old defs.
        let (_, old_defs) = state.update_document(uri.clone(), 1, "x := 1\n".into());
        assert!(old_defs.is_none(), "first insert should have no old defs");

        // Simulate absorbing a check result so the doc gets file_defs.
        let parsed = parse("x := 1\ny := 2\n");
        let cr = check_program(
            &parsed.program,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        state.absorb_result(&uri, &cr);

        // Update the document — should return old defs.
        let (_, old_defs) = state.update_document(uri.clone(), 2, "x := 3\n".into());
        let old = old_defs.expect("second update should have old defs");
        assert!(old.bindings.contains(&"x".to_string()));
        assert!(old.bindings.contains(&"y".to_string()));
    }

    #[test]
    fn remove_document_returns_defs() {
        let state = make_state();
        let uri: Url = "file:///test.zz".parse().unwrap();

        state.update_document(uri.clone(), 1, "z := 5\n".into());
        let parsed = parse("z := 5\n");
        let cr = check_program(
            &parsed.program,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        state.absorb_result(&uri, &cr);

        // Remove — should return file_defs.
        let defs = state.remove_document(&uri).expect("should return defs");
        assert!(defs.bindings.contains(&"z".to_string()));
        // Document should be gone.
        assert!(!state.documents.contains_key(&uri));
    }

    #[test]
    fn absorb_result_stores_file_defs() {
        let state = make_state();
        let uri: Url = "file:///test.zz".parse().unwrap();

        state.update_document(uri.clone(), 1, "a := 1\n".into());
        let parsed = parse("a := 1\n");
        let cr = check_program(
            &parsed.program,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        state.absorb_result(&uri, &cr);

        let doc = state.documents.get(&uri).unwrap();
        let fd = doc
            .file_defs
            .as_ref()
            .expect("should have file_defs after absorb");
        assert!(fd.bindings.contains(&"a".to_string()));
    }

    #[test]
    fn prune_on_update_prevents_stale() {
        let state = make_state();
        let uri: Url = "file:///test.zz".parse().unwrap();

        // v1: defines x and y.
        state.update_document(uri.clone(), 1, "x := 1\ny := 2\n".into());
        let parsed = parse("x := 1\ny := 2\n");
        let cr = check_program(
            &parsed.program,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        state.absorb_result(&uri, &cr);
        assert!(state.bindings.read().unwrap().contains_key("x"));
        assert!(state.bindings.read().unwrap().contains_key("y"));

        // v2: defines only x (y removed). Prune old defs first.
        let (_, old_defs) = state.update_document(uri.clone(), 2, "x := 3\n".into());
        if let Some(old) = &old_defs {
            state.prune_defs(old);
        }
        // After prune, y should be gone from global seed.
        assert!(!state.bindings.read().unwrap().contains_key("y"));
    }

    #[test]
    fn close_clears_defs() {
        let state = make_state();
        let uri: Url = "file:///test.zz".parse().unwrap();

        state.update_document(uri.clone(), 1, "w := 99\n".into());
        let parsed = parse("w := 99\n");
        let cr = check_program(
            &parsed.program,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        state.absorb_result(&uri, &cr);
        assert!(state.bindings.read().unwrap().contains_key("w"));

        // Close → prune + remove.
        let defs = state.remove_document(&uri).unwrap();
        state.prune_defs(&defs);
        assert!(!state.bindings.read().unwrap().contains_key("w"));
        assert!(!state.documents.contains_key(&uri));
    }

    #[test]
    fn workspace_scanned_flag() {
        let state = make_state();
        assert!(!state
            .workspace_scanned
            .load(std::sync::atomic::Ordering::SeqCst));
        state
            .workspace_scanned
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(state
            .workspace_scanned
            .load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn dependency_tracking() {
        let state = make_state();
        let uri_a: Url = "file:///a.zz".parse().unwrap();
        let uri_b: Url = "file:///b.zz".parse().unwrap();
        let uri_c: Url = "file:///c.zz".parse().unwrap();

        // b and c depend on a.
        state.record_dependency(uri_a.clone(), uri_b.clone());
        state.record_dependency(uri_a.clone(), uri_c.clone());

        let deps = state.get_dependents(&uri_a);
        assert_eq!(deps.len(), 2);
        assert!(deps.contains(&uri_b));
        assert!(deps.contains(&uri_c));

        // d has no dependents.
        let uri_d: Url = "file:///d.zz".parse().unwrap();
        assert!(state.get_dependents(&uri_d).is_empty());
    }

    #[test]
    fn content_hash_stable_and_sensitive() {
        assert_eq!(content_hash("x := 1\n"), content_hash("x := 1\n"));
        assert_ne!(content_hash("x := 1\n"), content_hash("x := 2\n"));
        assert_ne!(content_hash("x := 1\n"), content_hash("x := 1 \n"));
    }

    #[test]
    fn needs_recheck_matrix() {
        let hash = content_hash("x := 1\n");
        // No prior result: always check.
        assert!(needs_recheck(None, None, hash, 0, false));
        assert!(needs_recheck(Some(hash), Some(0), hash, 0, false));
        // Identical text and seed: skip.
        assert!(!needs_recheck(Some(hash), Some(3), hash, 3, true));
        // Text changed: check.
        assert!(needs_recheck(
            Some(content_hash("old")),
            Some(3),
            hash,
            3,
            true
        ));
        // Seed moved under identical text: check (stale dependent).
        assert!(needs_recheck(Some(hash), Some(3), hash, 4, true));
    }

    #[test]
    fn record_dependency_dedupes_and_rejects_self() {
        let state = make_state();
        let uri_a: Url = "file:///a.zz".parse().unwrap();
        let uri_b: Url = "file:///b.zz".parse().unwrap();
        state.record_dependency(uri_a.clone(), uri_b.clone());
        state.record_dependency(uri_a.clone(), uri_b.clone());
        state.record_dependency(uri_a.clone(), uri_a.clone());
        let deps = state.get_dependents(&uri_a);
        assert_eq!(deps, vec![uri_b]);
    }

    #[test]
    fn transitive_dependents_bfs_cycle_safe() {
        let state = make_state();
        let uri_a: Url = "file:///a.zz".parse().unwrap();
        let uri_b: Url = "file:///b.zz".parse().unwrap();
        let uri_c: Url = "file:///c.zz".parse().unwrap();
        // b observes a, c observes b, a observes c (import cycle).
        state.record_dependency(uri_a.clone(), uri_b.clone());
        state.record_dependency(uri_b.clone(), uri_c.clone());
        state.record_dependency(uri_c.clone(), uri_a.clone());
        let walked = state.transitive_dependents(&uri_a);
        // BFS from a: b first, then c; the root never reappears.
        assert_eq!(walked, vec![uri_b, uri_c]);
    }

    #[test]
    fn seed_version_bumps_on_absorb_and_prune() {
        let state = make_state();
        assert_eq!(state.seed_version(), 0);
        let uri: Url = "file:///test.zz".parse().unwrap();
        state.update_document(uri.clone(), 1, "x := 1\n".into());
        let parsed = parse("x := 1\n");
        let cr = check_program(
            &parsed.program,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        state.absorb_result(&uri, &cr);
        assert_eq!(state.seed_version(), 1);
        let defs = FileDefs {
            bindings: vec!["x".to_string()],
            funcs: vec![],
            structs: vec![],
            aliases: vec![],
            enums: vec![],
        };
        state.prune_defs(&defs);
        assert_eq!(state.seed_version(), 2);
    }

    #[test]
    fn typed_cache_roundtrip_and_invalidation() {
        // #phase7: typed entries persist, hit on identical content+seed,
        // invalidate when the seed moves (a dependency signature changed).
        let state = make_state();
        let path = PathBuf::from("/tmp/test.zz");
        let entry = TypedCacheEntry {
            content_hash: content_hash("x := 1\n"),
            seed_version: 3,
            interface_hash: "abc".to_string(),
            types: HashMap::new(),
            resolutions: HashMap::new(),
            diags: Vec::new(),
        };
        assert!(state.typed_get(&path).is_none(), "cold miss");
        state.typed_insert(path.clone(), entry.clone());
        let back = state.typed_get(&path).expect("warm hit");
        assert_eq!(back.interface_hash, "abc");
        assert!(back.types.is_empty());

        // Same content + seed: still a hit.
        let back2 = state.typed_get(&path).expect("still hit");
        assert_eq!(back2.seed_version, 3);

        // Seed moved (dependency signature changed): entry reflects the
        // newer seed on re-insert.
        let moved = TypedCacheEntry {
            seed_version: 4,
            ..entry.clone()
        };
        state.typed_insert(path.clone(), moved);
        let back3 = state.typed_get(&path).expect("updated hit");
        assert_eq!(back3.seed_version, 4);
    }
}
