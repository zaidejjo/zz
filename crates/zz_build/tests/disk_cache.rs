use std::collections::{HashMap, HashSet};

use zz_build::backend::{
    deserialize_frontend_output, reconstruct_compiled_program, serialize_frontend_output,
    FrontendCacheKey, FrontendOutput,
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
    }
}

fn make_test_key() -> FrontendCacheKey {
    FrontendCacheKey {
        path: "/test/main.zz".to_string(),
        features: FeatureSelection::default(),
        plugin_fingerprint: "0000000000000000".to_string(),
    }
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
}

#[test]
fn read_frontend_disk_cache_returns_none_when_missing() {
    let key = make_test_key();
    let result = zz_build::backend::read_frontend_disk_cache(&key, &[]).unwrap();
    assert!(result.is_none());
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
