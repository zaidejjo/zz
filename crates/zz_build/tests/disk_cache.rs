use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use zz_build::backend::{
    deserialize_frontend_output, frontend_source_fingerprint, read_frontend_disk_cache,
    reconstruct_compiled_program, serialize_frontend_output, write_frontend_disk_cache,
    CompiledProgram, FrontendDiskKey, FrontendOutput, LoadedModule,
};
use zz_checker::FuncSig;
use zz_frontend::ast::Program;
use zz_frontend::span::Span;
use zz_hir::{ReachableSet, TypedProgram};
use zz_pm::manifest::FeatureSelection;

fn make_test_frontend_output() -> FrontendOutput {
    FrontendOutput {
        tp: TypedProgram {
            program: Program {
                stmts: Vec::new(),
                span: Span::new(0, 0),
            },
            types: HashMap::new(),
            bindings: HashMap::new(),
            funcs: HashMap::new(),
            structs: HashMap::new(),
            pub_structs: HashMap::new(),
            enums: HashMap::new(),
            traits: HashMap::new(),
            trait_impls: HashMap::new(),
            try_converts: HashMap::new(),
            resolutions: HashMap::new(),
            module_origins: HashMap::new(),
            symbol_map: HashMap::new(),
            source_locations: HashMap::new(),
        },
        reach: ReachableSet {
            funcs: HashSet::from(["main.main".to_string()]),
            structs: HashSet::new(),
            natives: HashSet::new(),
        },
        main_key: "main.main".to_string(),
        source_digest: [1u8; 32],
        user_float: false,
        modules: 1,
    }
}

fn make_test_key() -> FrontendDiskKey {
    FrontendDiskKey {
        path: "/test/main.zz".to_string(),
        features: FeatureSelection::default(),
        plugin_fingerprint: "0000000000000000".to_string(),
        content_fingerprint: "test-content".to_string(),
    }
}

fn make_test_program() -> CompiledProgram {
    let out = make_test_frontend_output();
    CompiledProgram {
        tp: out.tp,
        reach: out.reach,
        main_key: out.main_key,
        source_digest: out.source_digest,
        modules: vec![LoadedModule {
            name: "main".to_string(),
            source: "func main() { }".to_string(),
            program: Program {
                stmts: Vec::new(),
                span: Span::new(0, 0),
            },
        }],
        natives: HashMap::new(),
        consts: HashMap::new(),
        import_aliases: HashMap::new(),
        stdlib_aliases: Vec::new(),
        stdlib_modules: Vec::new(),
        stdlib_selectives: Vec::new(),
        stdlib_wildcards: Vec::new(),
        plugin_funcs: Vec::new(),
        entry_path: "/test/main.zz".to_string(),
        files: Vec::new(),
        user_float: out.user_float,
    }
}

/// Run `f` with `ZZ_HOME` pointed at a private temp dir so disk-cache tests
/// never touch the real user cache and never see each other's entries.
fn with_temp_home<R>(f: impl FnOnce() -> R) -> R {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "zz-frontend-disk-cache-test-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let scope = zz_paths::paths::env_scope(&[("ZZ_HOME", Some(dir.clone().into_os_string()))]);
    let out = f();
    drop(scope);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

#[test]
fn frontend_output_serialize_deserialize_round_trip() {
    let out = make_test_frontend_output();
    let bytes = serialize_frontend_output(&out);
    let back = deserialize_frontend_output(&bytes).unwrap();
    assert_eq!(out.tp.program.stmts.len(), back.tp.program.stmts.len());
    assert_eq!(out.reach.funcs, back.reach.funcs);
    assert_eq!(out.main_key, back.main_key);
    assert_eq!(out.source_digest, back.source_digest);
    assert_eq!(out.user_float, back.user_float);
    assert_eq!(out.modules, back.modules);
}

#[test]
fn read_frontend_disk_cache_returns_none_when_missing() {
    with_temp_home(|| {
        let key = make_test_key();
        assert!(read_frontend_disk_cache(&key, &[]).is_none());
    });
}

#[test]
fn write_then_read_hits_through_disk_paths() {
    with_temp_home(|| {
        let key = make_test_key();
        let prog = make_test_program();
        write_frontend_disk_cache(&key, &prog).unwrap();
        assert!(key.entry_path().is_file());
        let (got, modules) = read_frontend_disk_cache(&key, &[]).expect("disk entry must hit");
        assert_eq!(got.main_key, "main.main");
        assert_eq!(got.source_digest, [1u8; 32]);
        assert_eq!(modules, 1);
    });
}

#[test]
fn content_hash_change_misses_the_entry() {
    with_temp_home(|| {
        let key = make_test_key();
        write_frontend_disk_cache(&key, &make_test_program()).unwrap();
        let edited = FrontendDiskKey {
            content_fingerprint: "edited-content".to_string(),
            ..make_test_key()
        };
        assert!(read_frontend_disk_cache(&edited, &[]).is_none());
        assert!(read_frontend_disk_cache(&key, &[]).is_some());
    });
}

#[test]
fn corrupt_entry_is_removed_and_reported_as_miss() {
    with_temp_home(|| {
        let key = make_test_key();
        write_frontend_disk_cache(&key, &make_test_program()).unwrap();
        std::fs::write(key.entry_path(), b"not a frontend entry").unwrap();
        assert!(read_frontend_disk_cache(&key, &[]).is_none());
        assert!(
            !key.entry_path().parent().unwrap().exists(),
            "unusable entry dir must be removed"
        );
    });
}

#[test]
fn short_or_mismatched_entries_are_rejected_without_panic() {
    // The old length guard (< 12) then indexed data[8..16]: a 12..15-byte
    // entry panicked instead of being treated as corrupt.
    for len in 0..=15 {
        assert!(
            deserialize_frontend_output(&vec![0u8; len]).is_err(),
            "len {len} must be rejected"
        );
    }
    let mut wrong_version = serialize_frontend_output(&make_test_frontend_output());
    wrong_version[0] = 0xff;
    assert!(deserialize_frontend_output(&wrong_version).is_err());
    let valid = serialize_frontend_output(&make_test_frontend_output());
    assert!(deserialize_frontend_output(&valid[..valid.len() - 1]).is_err());
}

#[test]
fn reconstruct_compiled_program_has_default_vm_fields() {
    let out = make_test_frontend_output();
    let key = make_test_key();
    let plugin_funcs: Vec<(String, FuncSig)> = Vec::new();
    let prog = reconstruct_compiled_program(&out, &key, &plugin_funcs);
    assert_eq!(prog.main_key, "main.main");
    assert_eq!(prog.source_digest, [1u8; 32]);
    assert!(prog.modules.is_empty());
    assert!(prog.natives.is_empty());
    assert!(prog.files.is_empty());
    assert!(!prog.user_float);
}

#[test]
fn source_fingerprint_changes_when_a_project_file_changes() {
    let dir = std::env::temp_dir().join(format!("zz-fp-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.zz");
    let sibling = dir.join("other.zz");
    std::fs::write(&main, "func main() { }").unwrap();
    let before = frontend_source_fingerprint(&main).unwrap();
    std::fs::write(&sibling, "func helper() -> int { return 1 }").unwrap();
    let sibling_edit = frontend_source_fingerprint(&main).unwrap();
    assert_ne!(
        before, sibling_edit,
        "sibling edit must change the frontend key"
    );
    std::fs::write(&main, "func main() { print(1) }").unwrap();
    let entry_edit = frontend_source_fingerprint(&main).unwrap();
    assert_ne!(
        sibling_edit, entry_edit,
        "entry edit must change the frontend key"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn relative_and_absolute_paths_share_a_key() {
    let dir = std::env::temp_dir().join(format!("zz-fp-rel-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let main = dir.join("main.zz");
    std::fs::write(&main, "func main() { }").unwrap();
    let abs = frontend_source_fingerprint(&main).unwrap();
    let rel_path = Path::new("main.zz");
    let prev = std::env::current_dir().unwrap();
    std::env::set_current_dir(&dir).unwrap();
    let rel = frontend_source_fingerprint(rel_path).unwrap();
    std::env::set_current_dir(prev).unwrap();
    assert_eq!(abs, rel, "same file must fingerprint identically");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn background_frontend_write_is_flushed() {
    let base = std::env::temp_dir().join(format!("zz-fp-bg-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let home = base.join("home");
    let proj = base.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let main = proj.join("main.zz");
    std::fs::write(&main, "func main() -> int { return 7 }").unwrap();
    let _scope = zz_paths::paths::env_scope(&[("ZZ_HOME", Some(home.clone().into_os_string()))]);
    let fp = frontend_source_fingerprint(&main).unwrap();
    let prog = zz_build::compile_frontend_for_aot(
        &main,
        "main",
        &FeatureSelection::default(),
        &fp,
        false,
        &zz_build::NoopObserver,
    )
    .unwrap();
    assert!(std::path::Path::new(&prog.entry_path).exists());
    // The write runs on a background thread; the flush is what makes the
    // entry visible before the process/builder returns.
    zz_build::backend::flush_frontend_cache_writes();
    let entries: Vec<_> = std::fs::read_dir(home.join("cache").join("frontend"))
        .unwrap()
        .flatten()
        .map(|e| e.path().join("frontend_output.bin"))
        .filter(|p| p.is_file())
        .collect();
    assert_eq!(entries.len(), 1, "expected one flushed entry: {entries:?}");
    let _ = std::fs::remove_dir_all(&base);
}
