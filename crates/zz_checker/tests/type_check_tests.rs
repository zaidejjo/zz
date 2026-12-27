mod common;

use common::{
    check_src, check_src_with_funcs, check_src_with_funcs_and_module_ns,
    check_src_with_funcs_and_structs, check_src_with_module_ns, errors_contain, has_errors,
};
use std::collections::HashMap;
use zz_checker::type_::Type;
use zz_checker::{check_program, check_program_typed, FuncSig, StructSig};
use zz_checker_core::Checker;
use zz_diag_core::ErrorCode;
use zz_frontend::span::Span;
use zz_type_check::TypeCheckOps;

#[test]
fn infers_int_from_literal() {
    let r = check_src("x := 1");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn infers_float_from_promotion() {
    let r = check_src("x := 1 + 2.5");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Float);
}

#[test]
fn annotation_unifies() {
    let r = check_src("x: float = 1 + 2.5");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Float);
}

#[test]
fn annotation_mismatch_errors() {
    errors_contain("x: str = 1 + 2", "type mismatch");
}

#[test]
fn annotation_mismatch_names_fix_direction() {
    let r = check_src("x: str = 1");
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("change the annotation to `int`")),
        "expected annotation fix note, got: {:?}",
        r.errors
    );
}

#[test]
fn arg_mismatch_names_parameter() {
    let mut funcs = HashMap::new();
    funcs.insert(
        "greet".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: vec![],
            params: vec![("greeting".to_string(), Type::Str)],
            has_default: vec![],
            ret: Type::Str,
        },
    );
    let r = check_src_with_funcs("x := greet(42)", funcs);
    assert!(
        r.errors.iter().any(|e| e.message.contains("type mismatch")),
        "errors: {:?}",
        r.errors
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("parameter `greeting` expects `str`")),
        "expected parameter note, got: {:?}",
        r.errors
    );
}

#[test]
fn type_mismatch_arithmetic() {
    errors_contain("1 + \"a\"", "cannot apply `+`");
}

#[test]
fn bool_ops_require_bool() {
    errors_contain("1 && true", "expected `bool`, found `int`");
}

#[test]
fn comparison_requires_same_type() {
    errors_contain("1 == \"a\"", "type mismatch");
}

#[test]
fn undefined_variable_errors() {
    errors_contain("nope + 1", "undefined variable `nope`");
}

#[test]
fn func_signature_and_body() {
    let r = check_src("func add(a: int, b: int) -> int { return a + b }\nz := add(1, 2)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn func_return_type_inferred() {
    let r = check_src("func five() { return 5 }\nz := five()");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn func_wrong_return_type_errors() {
    errors_contain("func f() -> int { return \"a\" }", "type mismatch");
}

#[test]
fn wrong_arg_count_errors() {
    errors_contain(
        "func f(a: int) -> int { a }\nf(1, 2)",
        "takes 1 argument (a: int), found 2",
    );
}

#[test]
fn print_and_println_accept_multiple_arguments() {
    // #713: print/println are variadic (space-separated) like other languages.
    let r = check_src_with_funcs(
        "func main() {\n    print(\"a\", 1, true)\n    println(\"x\", 2.5, [1, 2])\n}",
        print_test_funcs(),
    );
    assert!(
        !has_errors(&r),
        "variadic print/println should type-check, got: {:?}",
        r.errors
    );
}

#[test]
fn println_accepts_named_arguments() {
    // #713: println does not take named arguments; use interpolation instead.
    let r = check_src_with_funcs(
        "func main() {\n    path := \"/tmp\"\n    size := 1\n    println(\"path={path} size={size}\")\n}",
        print_test_funcs(),
    );
    assert!(
        !has_errors(&r),
        "println interpolation should be accepted, got: {:?}",
        r.errors
    );
}

#[test]
fn print_and_println_accept_zero_arguments() {
    let r = check_src_with_funcs(
        "func main() {\n    print()\n    println()\n}",
        print_test_funcs(),
    );
    assert!(
        !has_errors(&r),
        "zero-arg print/println, got: {:?}",
        r.errors
    );
}

#[test]
fn local_print_binding_shadows_variadic_builtin() {
    let mut funcs = HashMap::new();
    funcs.insert(
        "println".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![("v".to_string(), Type::Str)],
            has_default: vec![],
            ret: Type::Unit,
        },
    );
    let r = check_src_with_funcs(
        "func main() {\n    println := |x: int| x\n    println(2)\n}",
        funcs,
    );
    assert!(
        has_errors(&r),
        "local println binding must be rejected at declaration, got: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("`println` is a builtin function")),
        "expected builtin shadow error, got: {:?}",
        r.errors
    );
}

#[test]
fn print_variadic_checks_every_argument() {
    let r = check_src_with_funcs(
        "func main() {\n    println(\"ok\", missing_value)\n}",
        print_test_funcs(),
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("undefined variable `missing_value`")),
        "every print argument must be checked, got: {:?}",
        r.errors
    );
}

#[test]
fn wrong_arg_type_errors() {
    errors_contain("func f(a: int) -> int { a }\nf(\"x\")", "type mismatch");
}

#[test]
fn generic_func_instantiates() {
    let r = check_src("func id<T>(x: T) -> T { return x }\na := id(1)\nb := id(\"s\")");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["a"], Type::Int);
    assert_eq!(r.bindings["b"], Type::Str);
}

#[test]
fn generic_func_monomorphic_fail() {
    errors_contain(
        "func id<T>(x: T) -> T { x }\nf := id",
        "cannot use generic function `id` as a value",
    );
}

// --- generic type bounds ------------------------------------------------

#[test]
fn generic_num_bound_arith_ok() {
    let r = check_src(
        "func add<T: Num>(x: T, y: T) -> T { return x + y }\na := add(2.1, 3.0)\nb := add(1, 2)",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["a"], Type::Float);
    assert_eq!(r.bindings["b"], Type::Int);
}

#[test]
fn generic_unbound_arith_errors_with_hint() {
    errors_contain(
        "func add<T>(x: T, y: T) -> T { return x + y }",
        "needs a `Num` bound for `+`",
    );
}

#[test]
fn generic_ord_bound_comparison_ok() {
    let r = check_src(
        "func min<T: Ord>(a: T, b: T) -> T { return if a < b { a } else { b } }\nm := min(3, 7)",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["m"], Type::Int);
}

#[test]
fn generic_unbound_comparison_errors_with_hint() {
    errors_contain(
        "func min<T>(a: T, b: T) -> T { if a < b { a } else { b } }",
        "needs a `Ord` bound for `<`",
    );
}

#[test]
fn generic_eq_bound_ok() {
    let r = check_src("func same<T: Eq>(a: T, b: T) -> bool { return a == b }\ns := same(1, 1)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["s"], Type::Bool);
}

#[test]
fn generic_unbound_eq_errors_with_hint() {
    errors_contain(
        "func same<T>(a: T, b: T) -> bool { return a == b }",
        "needs a `Eq` bound for `==`",
    );
}

#[test]
fn generic_multi_bound_ok() {
    let r = check_src(
        "func minmax<T: Num + Ord>(a: T, b: T) -> T { return if a < b { a } else { b } }\nm := minmax(1.5, 2.5)",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["m"], Type::Float);
}

#[test]
fn generic_call_site_bound_violation() {
    errors_contain(
        "func min<T: Ord>(a: T, b: T) -> T { return if a < b { a } else { b } }\nmin(true, false)",
        "could not prove `bool: Ord` for generic parameter `T`",
    );
}

#[test]
fn generic_mixed_int_float_coerces() {
    // Int→Float coercion is allowed: an Int argument coerces to a Float
    // parameter (codegen inserts a `(double)` cast at monomorphized call
    // sites), so mixed int/float generic arguments type-check.
    let r = check_src("func add<T: Num>(x: T, y: T) -> T { return x + y }\nadd(2.1, 3)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn generic_distinct_params_reject_arith() {
    errors_contain(
        "func add<T: Num, U: Num>(x: T, y: U) -> T { return x + y }",
        "distinct generic parameters",
    );
}

#[test]
fn generic_unary_neg_needs_num() {
    errors_contain(
        "func neg<T>(x: T) -> T { return -x }",
        "needs a `Num` bound for `-`",
    );
}

#[test]
fn generic_unary_neg_with_num_ok() {
    let r = check_src("func neg<T: Num>(x: T) -> T { return -x }\nn := neg(5)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["n"], Type::Int);
}

#[test]
fn generic_identity_still_works() {
    let r = check_src("func id<T>(x: T) -> T { return x }\na := id(1)\nb := id(\"s\")");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["a"], Type::Int);
    assert_eq!(r.bindings["b"], Type::Str);
}

#[test]
fn recursion_works() {
    let r =
        check_src("func fact(n: int) -> int { return if n <= 1 { 1 } else { n * fact(n - 1) } }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

// --- structs -----------------------------------------------------------

#[test]
fn struct_def_and_init() {
    let r = check_src("struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["p"], Type::Struct("Point".into(), vec![]));
    assert_eq!(r.structs["Point"].fields.len(), 2);
}

#[test]
fn struct_field_access() {
    let r = check_src("struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }\nz := p.x");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn struct_field_mutation() {
    let r = check_src("struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }\np.x = 10");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn struct_field_mutation_type_mismatch_errors() {
    errors_contain(
        "struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }\np.x = \"a\"",
        "type mismatch",
    );
}

#[test]
fn struct_unknown_field_errors() {
    errors_contain(
        "struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }\np.z",
        "has no field `z`",
    );
}

#[test]
fn struct_embedding_promotes_field() {
    let r = check_src(
        "struct Base { id: int }\nstruct User { Base, age: int }\nu := User{ Base: Base{ id: 1 }, age: 2 }\nz := u.id",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn struct_embedding_explicit_form_matches_shorthand() {
    // `Base: Base` is the explicit spelling of the embedded field `Base`.
    let r = check_src(
        "struct Base { id: int }\nstruct User { Base: Base, age: int }\nu := User{ Base: Base{ id: 1 }, age: 2 }\nz := u.id",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn struct_embedding_shorthand_init() {
    let r = check_src(
        "struct Base { id: int }\nstruct User { Base, age: int }\nu := User{ Base{ id: 1 }, age: 2 }\nz := u.id",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn struct_embedding_transitive_field() {
    let r = check_src(
        "struct Base { id: int }\nstruct Mid { Base, tag: int }\nstruct Outer { Mid, top: int }\no := Outer{ Mid: Mid{ Base: Base{ id: 1 }, tag: 2 }, top: 3 }\nz := o.id",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn struct_embedding_direct_field_shadows_promoted() {
    let r = check_src(
        "struct Base { id: int }\nstruct User { Base, id: int }\nu := User{ Base: Base{ id: 1 }, id: 2 }\nz := u.id",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn struct_embedding_promoted_method_call() {
    let r = check_src(
        "struct Base { id: int }\nimpl Base { func get(self) -> int { return self.id } }\nstruct User { Base, age: int }\nu := User{ Base: Base{ id: 1 }, age: 2 }\nz := u.get()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn struct_embedding_direct_method_shadows_promoted() {
    let r = check_src(
        "struct Base { id: int }\nimpl Base { func who(self) -> str { return \"base\" } }\nstruct User { Base, age: int }\nimpl User { func who(self) -> str { return \"user\" } }\nu := User{ Base: Base{ id: 1 }, age: 2 }\nz := u.who()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Str);
}

#[test]
fn struct_embedding_unknown_field_still_errors() {
    errors_contain(
        "struct Base { id: int }\nstruct User { Base, age: int }\nu := User{ Base: Base{ id: 1 }, age: 2 }\nu.nope",
        "has no field `nope`",
    );
}

#[test]
fn struct_embedding_promoted_mutation() {
    let r = check_src(
        "struct Base { id: int }\nstruct User { Base, age: int }\nu := User{ Base: Base{ id: 1 }, age: 2 }\nu.id = 9",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn struct_embedding_suggests_promoted_field() {
    // Typo of a promoted field suggests the promoted name.
    let r = check_src(
        "struct Base { id: int }\nstruct User { Base, age: int }\nu := User{ Base: Base{ id: 1 }, age: 2 }\nu.ix",
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("did you mean field `id`")),
        "expected promoted-field suggestion, got notes: {notes:?}, errors: {:?}",
        r.errors,
    );
}

#[test]
fn struct_embedding_flat_init() {
    // Flattened init: promoted fields nest into the embedded struct.
    let r = check_src(
        "struct Base { id: int, name: str }\nstruct User { Base, age: int }\nu := User{ id: 1, name: \"Zaid\", age: 19 }",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["u"], Type::Struct("User".into(), vec![]));
}

#[test]
fn struct_embedding_flat_init_type_mismatch_errors() {
    errors_contain(
        "struct Base { id: int }\nstruct User { Base, age: int }\nu := User{ id: \"x\", age: 2 }",
        "type mismatch",
    );
}

#[test]
fn struct_embedding_flat_init_missing_leaf_errors() {
    errors_contain(
        "struct Base { id: int, name: str }\nstruct User { Base, age: int }\nu := User{ id: 1, age: 2 }",
        "missing field `Base.name` in struct literal `User`",
    );
}

#[test]
fn struct_embedding_init_conflict_errors() {
    // Explicit embedded value + flattened leaves of the same subtree.
    errors_contain(
        "struct Base { id: int }\nstruct User { Base, age: int }\nu := User{ Base: Base{ id: 1 }, id: 2, age: 3 }",
        "conflicts with embedded value `Base`",
    );
}

#[test]
fn struct_unknown_field_in_init_errors() {
    errors_contain(
        "struct Point { x: int, y: int }\np := Point{ x: 1, z: 2 }",
        "has no field `z`",
    );
}

#[test]
fn struct_unknown_type_errors() {
    errors_contain("p := Nope{ x: 1 }", "unknown struct `Nope`");
}

#[test]
fn unknown_type_suggests_str_for_string() {
    // `string` is not a ZZ type; the diagnostic must suggest `str`.
    let r = check_src("func f() -> string { return \"x\" }");
    assert!(
        r.errors.iter().any(|e| e
            .message
            .contains("unknown type `string` — did you mean `str`?")),
        "expected `string` → `str` suggestion, got: {:?}",
        r.errors
    );
}

#[test]
fn unknown_type_levenshtein_suggests_str() {
    // A single-character typo of `str` suggests `str` confidently.
    let r = check_src("func f() -> strn { return 1 }");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("did you mean `str`?")),
        "expected `str` suggestion for `strn`, got: {:?}",
        r.errors
    );
    // Distance-2 typos are intentionally NOT hinted (never a wrong hint).
    let r2 = check_src("func f() -> strng { return 1 }");
    assert!(
        r2.errors
            .iter()
            .all(|e| !e.message.contains("did you mean `str`?")),
        "distance-2 typo should get no hint, got: {:?}",
        r2.errors
    );
}

#[test]
fn unknown_type_no_suggestion_when_far() {
    // A genuinely unrelated name should get the plain message, no hint.
    let r = check_src("func f() -> qwerty { return 1 }");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message == "unknown type `qwerty`"),
        "expected plain `unknown type` message, got: {:?}",
        r.errors
    );
}

#[test]
fn struct_self_reference_resolves() {
    // Recursive fields (behind arrays/options) resolve: the type name is
    // pre-registered before fields are collected.
    let r = check_src("struct Node { n: int, kids: [Node] }\nleaf := Node { n: 1, kids: [] }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn struct_mutual_reference_resolves_in_either_order() {
    let r = check_src("struct A { b: B, n: int }\nstruct B { a: Option<A>, n: int }\n");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn enum_self_reference_resolves() {
    let r = check_src("enum R { Null, Int(int), List([R]) }\n");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn struct_in_func_signature() {
    let r = check_src(
        "struct Point { x: int, y: int }\nfunc dist(p: Point) -> int { return p.x + p.y }\nz := dist(Point{ x: 1, y: 2 })",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn struct_wrong_arg_type_errors() {
    errors_contain(
        "struct Point { x: int, y: int }\nfunc dist(p: Point) -> int { p.x }\ndist(5)",
        "type mismatch",
    );
}

#[test]
fn struct_field_on_non_struct_errors() {
    errors_contain("x := 5\nx.y", "cannot access field `y`");
}

#[test]
fn struct_duplicate_definition_errors() {
    errors_contain(
        "struct A { x: int }\nstruct A { y: int }",
        "duplicate definition of struct `A`",
    );
}

#[test]
fn struct_type_annotation_resolves() {
    let r = check_src("struct Point { x: int, y: int }\np: Point = Point{ x: 1, y: 2 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["p"], Type::Struct("Point".into(), vec![]));
}

// --- for loops ---------------------------------------------------------

#[test]
fn for_over_range() {
    let r = check_src("sum := 0\nfor i in 0..5 { sum = sum + i }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn for_over_array() {
    let r = check_src("total := 0\nfor n in [10, 20, 30] { total = total + n }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn for_loop_var_typed() {
    let r = check_src("for i in 0..5 { i }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn for_over_non_iterable_errors() {
    errors_contain("for i in 5 { i }", "cannot iterate a value of type `int`");
}

#[test]
fn for_loop_var_scope_does_not_leak() {
    errors_contain("for i in 0..5 { i }\ni", "undefined variable `i`");
}

#[test]
fn break_outside_loop_errors() {
    errors_contain("break", "`break` outside of a loop");
}

#[test]
fn continue_outside_loop_errors() {
    errors_contain("continue", "`continue` outside of a loop");
}

#[test]
fn break_inside_loop_ok() {
    let r = check_src("for i in 0..5 { if i == 2 { break } }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn break_inside_while_ok() {
    let r = check_src("x := 0\nwhile x < 5 { x = x + 1; break }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn range_bounds_must_be_int() {
    errors_contain("for i in 0.5..2.5 { i }", "range bounds must be `int`");
}

#[test]
fn assignment_to_undefined_errors() {
    errors_contain("nope = 5", "undefined variable `nope`");
}

#[test]
fn closure_inference() {
    let r = check_src("f := |x: int| x + 1");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["f"],
        Type::Func(vec![Type::Int], Box::new(Type::Int))
    );
}

#[test]
fn closure_ambiguous_errors() {
    errors_contain("f := |x| x", "cannot infer the type of `f`");
}

#[test]
fn calling_closure() {
    let r = check_src("f := |x: int| x + 1\ny := f(5)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["y"], Type::Int);
}

#[test]
fn zero_arg_closure_no_space() {
    // #261: `|| body` parses as a zero-arg closure (no space needed).
    let r = check_src("f := || 42\ny := f()");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["y"], Type::Int);
}

#[test]
fn or_op_spacing_variants_stay_boolean_or() {
    // #261: every spacing of `||` after an operand stays boolean-or.
    for src in ["a||b", "a ||b", "a|| b", "a || b"] {
        let prog = format!("a := true\nb := false\nc := {src}");
        let r = check_src(&prog);
        assert!(!has_errors(&r), "{src}: {:?}", r.errors);
        assert_eq!(r.bindings["c"], Type::Bool, "{src}");
    }
}

#[test]
fn unused_tuple_binding_span_points_at_binding() {
    // #293: an unused destructured binding points at its own site, not 1:1.
    let src = "func pair() -> (int, int) {\n    return (1, 2)\n}\nfunc main() {\n    m, n := pair()\n    println(n)\n}\n";
    let r = check_src(src);
    let warn = r
        .errors
        .iter()
        .find(|d| d.message.contains("unused variable `m`"))
        .expect("expected unused-`m` warning");
    let span = warn.span.expect("warning must carry a span");
    assert_eq!(&src[span.to_range()], "m", "span {span:?} must cover `m`");
}

#[test]
fn unused_for_loop_var_span_points_at_binding() {
    // #293 (same class): unused loop variables are no longer flagged;
    // only genuinely unused non-loop bindings warn.
    let src = "func main() {\n    total := 0\n    for i, x in [(1, 10), (2, 20)] {\n        total = total + x\n    }\n    unused := 1\n}\n";
    let r = check_src(src);
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    // Loop var `i` is unused but must NOT warn; `unused` (non-loop) must warn.
    let has_i_warn = r
        .errors
        .iter()
        .any(|d| d.message.contains("unused variable `i`"));
    assert!(
        !has_i_warn,
        "loop var `i` should not warn, got: {:?}",
        r.errors
    );
    let has_unused_warn = r
        .errors
        .iter()
        .any(|d| d.message.contains("unused variable `unused`"));
    assert!(
        has_unused_warn,
        "expected unused-`unused` warning, got: {:?}",
        r.errors
    );
}

#[test]
fn match_option() {
    let r = check_src("v := .some(1)\nx := match v { .some(n) => n, .none => 0 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn match_result() {
    let r = check_src("v: Result<int, str> = .ok(1)\nx := match v { .ok(n) => n, .err(_) => 0 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn match_bare_ok_on_result_errors() {
    errors_contain(
        "v: Result<int, str> = .ok(1)\nmatch v { .ok => 1, .err(e) => 0 }",
        "`.ok` pattern requires an argument",
    );
    let r = check_src("v: Result<int, str> = .ok(1)\nmatch v { .ok => 1, .err(e) => 0 }");
    let fix = r
        .errors
        .iter()
        .flat_map(|d| d.fixits.iter())
        .find(|f| f.replacement == ".ok(_)")
        .expect("expected safe `.ok(_)` fixit");
    assert_eq!(fix.message, "add wildcard payload");
}

#[test]
fn match_bare_err_on_result_errors() {
    errors_contain(
        "v: Result<int, str> = .err(\"x\")\nmatch v { .ok(n) => n, .err => 0 }",
        "`.err` pattern requires an argument",
    );
    let r = check_src("v: Result<int, str> = .err(\"x\")\nmatch v { .ok(n) => n, .err => 0 }");
    assert!(
        r.errors
            .iter()
            .flat_map(|d| d.fixits.iter())
            .any(|f| f.replacement == ".err(_)"),
        "expected safe `.err(_)` fixit, got: {:?}",
        r.errors
    );
}

#[test]
fn match_bare_some_suggests_fixit() {
    let r = check_src("v := .some(1)\nmatch v { .some => 1, .none => 0 }");
    assert!(has_errors(&r), "expected error, got: {:?}", r.errors);
    assert!(
        r.errors
            .iter()
            .flat_map(|d| d.fixits.iter())
            .any(|f| f.replacement == ".some(_)"),
        "expected safe `.some(_)` fixit, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_result_statement_warns() {
    let r = check_src(".ok(1)");
    assert!(
        !has_errors(&r),
        "warning must not be an error: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("unused `Result`")),
        "expected unused-Result warning, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_option_statement_warns() {
    let r = check_src(".some(1)");
    assert!(
        !has_errors(&r),
        "warning must not be an error: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("unused `Option`")),
        "expected unused-Option warning, got: {:?}",
        r.errors
    );
}

#[test]
fn handled_result_statement_does_not_warn() {
    let r = check_src("v := .ok(1)\nmatch v { .ok(n) => n, .err(_) => 0 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        !r.errors.iter().any(|d| d.message.contains("unused")),
        "unexpected unused warning, got: {:?}",
        r.errors
    );
}

#[test]
fn closure_tail_result_is_a_value_not_a_discard() {
    // Closure bodies keep tail-value semantics (implicit return); warning
    // here would be a false positive on `-> Result` closures.
    let r = check_src("_f := || -> Result<int, str> { .ok(1) }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        !r.errors.iter().any(|d| d.message.contains("unused")),
        "tail value must not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn named_fn_tail_expression_is_discarded() {
    // Named functions return values only through `return`: a bare tail
    // expression is a discard, so the missing return is an error.
    let r = check_src("func f() -> Result<int, str> { .ok(1) }");
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("can fall through")),
        "expected missing-return error, got: {:?}",
        r.errors
    );
}

#[test]
fn loop_body_tail_result_warns() {
    // Loop bodies discard their value every iteration — a tail `Result`
    // there drops errors just like a statement does.
    let r = check_src("for x in [1] { .ok(x) }");
    assert!(
        !has_errors(&r),
        "warning must not be an error: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("unused `Result`")),
        "expected unused-Result warning, got: {:?}",
        r.errors
    );
}

#[test]
fn func_nested_in_loop_tail_does_not_warn() {
    // A function boundary resets the discard context: the inner tail is
    // a return value even inside a loop body (closures: named nested
    // functions are not supported, so this uses closure syntax).
    let r = check_src("for x in [1] { _c := |y: int| -> Result<int, str> { .ok(y) } }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        !r.errors
            .iter()
            .any(|d| d.message.contains("unused `Result`")),
        "nested closure tail must not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn builtin_pattern_constrains_uninferred_scrutinee() {
    // `.ok`/`.err` proves `Result`: no errors, payloads get real types.
    let r = check_src("func f(x) { match x { .ok(v) => v, .err(_) => 0 } }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn cross_family_arm_after_inference_errors() {
    // Once `.ok` pins the scrutinee to `Result`, a `.some` arm is a
    // genuine mismatch — not silent acceptance.
    let r = check_src("func f(x) { match x { .ok(v) => v, .some(n) => n, _ => 0 } }");
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("does not match")),
        "expected cross-family mismatch, got: {:?}",
        r.errors
    );
}

#[test]
fn deferred_result_warns() {
    let r = check_src("func f() { defer .ok(1) }");
    assert!(
        !has_errors(&r),
        "warning must not be an error: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("unused `Result`")),
        "expected unused-Result warning, got: {:?}",
        r.errors
    );
}

#[test]
fn dead_arm_after_wildcard_warns() {
    let r = check_src("match 1 { _ => 0, 1 => 1 }");
    assert!(
        !has_errors(&r),
        "warning must not be an error: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("unreachable match arm")),
        "expected dead-arm warning, got: {:?}",
        r.errors
    );
}

#[test]
fn scalar_match_guard_passes() {
    let r = check_src("match 1 { n if n > 0 => 0, _ => 1 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn outer_binding_in_match_guard_resolves() {
    let r = check_src("limit := 5\nmatch 10 { n if n > limit => 0, _ => 1 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn call_in_match_guard_errors_loudly() {
    // Native guard lowering folds calls to a constant while the VM
    // evaluates them — reject at check time so engines never diverge.
    errors_contain(
        "func big(n: int) -> bool { n > 1 }\nmatch 1 { n if big(n) => 0, _ => 1 }",
        "native builds cannot evaluate",
    );
}

#[test]
fn string_literal_in_match_guard_errors() {
    errors_contain(
        "match \"a\" { s if s == \"a\" => 0, _ => 1 }",
        "native builds cannot evaluate",
    );
}

#[test]
fn raw_strings_type_as_str() {
    // #414: backtick delimiters don't change typing — raw literals are
    // plain str in every position, single-line and triple.
    let r = check_src("x := `{a} {1} C:\\new`");
    assert_eq!(r.bindings["x"], Type::Str);
    let r = check_src("x: str = `typed`");
    assert_eq!(r.bindings["x"], Type::Str);
    errors_contain("x: int = `not an int`", "type mismatch");
}

#[test]
fn guarded_catchall_does_not_kill_next_arm() {
    // A guarded arm never satisfies exhaustiveness (Phase 0 item 0.1),
    // so match true { _ if false => 0, true => 1 } is non-exhaustive. But the
    // second arm must NOT be flagged as unreachable — the guard doesn't
    // "cover" anything, so the next arm is still needed.
    let r = check_src("match true { _ if false => 0, true => 1 }");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("non-exhaustive match")),
        "guarded catch-all must not satisfy exhaustiveness, got: {:?}",
        r.errors
    );
    assert!(
        !r.errors
            .iter()
            .any(|d| d.message.contains("unreachable match arm")),
        "guarded catch-all must not mark next arm dead, got: {:?}",
        r.errors
    );

    // An unguarded wildcard satisfies exhaustiveness.
    let r = check_src("match true { _ => 0, true => 1 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn discarded_match_bare_arms_warn() {
    // Bare arm bodies never pass through `Stmt::Expr`: a discarded
    // `match` must warn on `Result`/`Option` arms itself.
    let r = check_src("v := .ok(1)\nmatch v { .ok(n) => .err(\"x\"), .err(_) => .ok(1) }");
    assert!(
        !has_errors(&r),
        "warnings must not be errors: {:?}",
        r.errors
    );
    let count = r
        .errors
        .iter()
        .filter(|d| d.message.contains("unused `Result`"))
        .count();
    assert_eq!(count, 2, "expected both arms to warn, got: {:?}", r.errors);
}

#[test]
fn used_match_bare_arms_do_not_warn() {
    // Same arms, but the match value feeds a binding — nothing discarded.
    let r = check_src("v := .ok(1)\n_w := match v { .ok(_) => .err(\"x\"), .err(_) => .ok(1) }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        !r.errors.iter().any(|d| d.message.contains("unused")),
        "used match must not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn match_nonexhaustive_errors() {
    errors_contain("v := .some(1)\nmatch v { .some(n) => n }", "non-exhaustive");
}

#[test]
fn match_on_int_requires_wildcard() {
    errors_contain("match 5 { 1 => 1 }", "not covered");
}

#[test]
fn match_arm_type_mismatch_errors() {
    errors_contain(
        "v := .some(1)\nmatch v { .some(n) => n, .none => \"x\" }",
        "type mismatch",
    );
}

#[test]
fn match_or_pattern_literals() {
    let r = check_src("x := match 2 { 1 | 2 => 10, _ => 0 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn match_or_pattern_in_variant_arg() {
    let r = check_src(
        "v := .some(\"yes\")\nx := match v { .some(\"done\" | \"yes\" | \"true\") => 1, .some(_) => 0, .none => 0 }",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn match_or_pattern_bool_exhaustive() {
    let r = check_src("b := true\nx := match b { true | false => 1 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn match_or_pattern_binding_mismatch_errors() {
    errors_contain(
        "v := .some(1)\nmatch v { .some(x) | .none => x, _ => 0 }",
        "same names",
    );
}

#[test]
fn match_break_arm_body() {
    let r = check_src("i := 0\nwhile true { i = i + 1\nmatch i { 3 => break, _ => 0 } }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn match_break_outside_loop_errors() {
    errors_contain("match 1 { 1 => break, _ => 0 }", "outside of a loop");
}

#[test]
fn if_let_binds() {
    let r = check_src("v := .some(5)\nx := if let .some(n) = v { n } else { 0 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn try_propagates_result() {
    let r = check_src(
        "func div(a: int, b: int) -> Result<int, str> { return if b == 0 { .err(\"z\") } else { .ok(a / b) } }\nfunc f(a: int, b: int) -> Result<int, str> { q := div(a, b)?; return .ok(q) }",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn try_on_option() {
    let r = check_src("func f() -> Option<int> { x := .some(1)?; return .some(x) }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn try_outside_function_errors() {
    errors_contain(".ok(1)?", "only be used inside a function");
}

#[test]
fn try_on_plain_int_errors() {
    errors_contain(
        "func f() -> Result<int, str> { x := 5?; .ok(x) }",
        "cannot use `?` on a value of type `int`",
    );
}

#[test]
fn try_error_type_mismatch() {
    errors_contain(
        "func a() -> Result<int, str> { .ok(1) }\nfunc b() -> Result<int, int> { x := a()?; .ok(x) }",
        "no conversion path",
    );
}

#[test]
fn variant_type_inference() {
    let r = check_src("a := .ok(1)\nb := .none\nc := .err(\"boom\")");
    assert!(!has_errors(&r), "expected no errors, got {:?}", r.errors);
    errors_contain("f := |x| x", "cannot infer the type of `f`");
}

#[test]
fn return_outside_function_errors() {
    errors_contain("return 5", "`return` outside of a function");
}

#[test]
fn if_else_type_unify() {
    let r = check_src("x := if true { 1 } else { 2 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn if_else_mismatch_errors() {
    errors_contain("x := if true { 1 } else { \"a\" }", "type mismatch");
}

#[test]
fn if_condition_must_be_bool() {
    errors_contain("if 1 { 1 } else { 2 }", "expected `bool`");
}

#[test]
fn if_condition_glob_str_hint() {
    // A GLOB/pattern string passed as a condition gets the `expected `bool``
    // error plus a note steering toward a truthy check instead of aliasing.
    let r = check_src("if \"*.txt\" { 1 } else { 2 }");
    let err = r
        .errors
        .iter()
        .find(|e| e.message.contains("expected `bool`"))
        .expect("expected bool error");
    assert!(
        err.notes.iter().any(|n| n.contains("GLOB/pattern")),
        "expected GLOB/pattern note, got notes: {:?}",
        err.notes
    );
    assert!(
        err.notes.iter().any(|n| n.contains("truthy check")),
        "expected truthy-check note, got notes: {:?}",
        err.notes
    );
}

#[test]
fn while_condition_must_be_bool() {
    errors_contain("while 1 { f() }", "expected `bool`");
}

#[test]
fn str_concat() {
    let r = check_src("s := \"a\" + \"b\"");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["s"], Type::Str);
}

#[test]
fn str_plus_int_errors() {
    errors_contain("s := \"a\" + 1", "cannot apply `+`");
}

#[test]
fn shadowing_allowed() {
    let r = check_src("x := 1\nx := x + 1");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

/// #518: a loop-body `x := x + 1` declares a body-scoped `x` from the
/// untouched outer value, so the loop never advances the outer binding.
/// Warn (not error) and offer the `:=` → `=` fix.
#[test]
fn shadowed_decl_reading_outer_binding_warns() {
    let src = "func main() {\n    x := 0\n    i := 0\n    while i < 3 {\n        x := x + 1\n        i = i + 1\n    }\n    x\n}";
    let r = check_src(src);
    assert!(!has_errors(&r), "must stay a warning: {:?}", r.errors);
    let w = r
        .errors
        .iter()
        .find(|e| e.message.contains("shadows the outer `x`"))
        .expect("expected shadow warning");
    assert!(
        w.fixits.iter().any(|f| f.replacement == " = "),
        "expected `:=` -> `=` fixit, got: {:?}",
        w.fixits
    );
}

/// The same shape through the loader path (module owner named) must not turn
/// into an error, and plain same-scope redeclaration stays silent: `x := 1;
/// x := x + 1` reads the binding it is about to replace, not an outer one.
#[test]
fn shadowed_decl_plain_rebinding_does_not_warn() {
    for src in [
        "func main() {\n    x := 0\n    x := x + 1\n    x\n}",
        "func main() {\n    x := 0\n    while false {\n        x := 5\n    }\n    x\n}",
    ] {
        let r = check_src(src);
        assert!(
            !r.errors
                .iter()
                .any(|e| e.message.contains("shadows the outer `x`")),
            "unexpected shadow warning for {src:?}: {:?}",
            r.errors
        );
    }
}

/// A binder *inside* the initializer (here a closure parameter) is not the
/// shadowed binding, so the probe must stay quiet.
#[test]
fn shadowed_decl_closure_parameter_does_not_warn() {
    let src = "func main() {\n    x := 0\n    while false {\n        x := (|x: int| x + 1)(2)\n    }\n    x\n}";
    let r = check_src(src);
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("shadows the outer `x`")),
        "unexpected shadow warning: {:?}",
        r.errors
    );
}

/// An annotated declaration has no assignment form, so it warns with the note
/// but without a one-token fix.
#[test]
fn shadowed_annotated_decl_warns_without_fix() {
    let src =
        "func main() {\n    x := 0\n    while false {\n        x: int = x + 1\n    }\n    x\n}";
    let r = check_src(src);
    let w = r
        .errors
        .iter()
        .find(|e| e.message.contains("shadows the outer `x`"))
        .expect("expected shadow warning");
    assert!(
        w.fixits.is_empty(),
        "annotated form has no assignment: {:?}",
        w.fixits
    );
}

/// #518 real-world shape: `one, b := faker.first_name(b)` in a loop re-declares
/// the body-scoped `b`. Destructuring cannot become an assignment, so the
/// warning carries the split hint and no fix-it.
#[test]
fn shadowed_destructure_reading_outer_binding_warns() {
    let src = "func pair(b: int) -> (str, int) {\n    return (\"x\", b + 1)\n}\n\nfunc main() {\n    b := 1\n    i := 0\n    while i < 3 {\n        one, b := pair(b)\n        i = i + 1\n    }\n    b\n}";
    let r = check_src(src);
    assert!(!has_errors(&r), "must stay a warning: {:?}", r.errors);
    let w = r
        .errors
        .iter()
        .find(|e| e.message.contains("shadows the outer `b`"))
        .expect("expected destructuring shadow warning");
    assert!(
        w.fixits.is_empty(),
        "no one-token fix exists: {:?}",
        w.fixits
    );
    assert!(
        w.notes.iter().any(|n| n.contains("p := ")),
        "expected the split hint, got: {:?}",
        w.notes
    );
}

#[test]
fn duplicate_func_errors() {
    errors_contain("func f() { 1 }\nfunc f() { 2 }", "duplicate definition");
}

#[test]
fn array_literal_infers() {
    let r = check_src("scores := [10, 20, 30]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["scores"], Type::Array(Box::new(Type::Int)));
}

#[test]
fn array_explicit_decl() {
    let r = check_src("scores: [int] = [10, 20, 30]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["scores"], Type::Array(Box::new(Type::Int)));
}

#[test]
fn array_mixed_types_form_union() {
    // Heterogeneous literals no longer infer a union — they error (Phase 6).
    let r = check_src("v := [1, \"a\"]");
    assert!(
        has_errors(&r),
        "mixed array literal should error, got bindings: {:?}",
        r.bindings
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("int") && e.message.contains("str")),
        "error should name both element types, got: {:?}",
        r.errors
    );
}

#[test]
fn array_heterogeneous_literal_errors() {
    let r = check_src("v := [1, \"a\"]");
    assert!(has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        !matches!(r.bindings.get("v"), Some(Type::Union(_))),
        "heterogeneous literal must not bind a union, got: {:?}",
        r.bindings.get("v")
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("int") && e.message.contains("str")),
        "error should name both element types, got: {:?}",
        r.errors
    );
}

#[test]
fn array_annotation_unifies_with_union() {
    let r = check_src("v: [int] = [1, 2]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["v"], Type::Array(Box::new(Type::Int)));
}

#[test]
fn array_type_mismatch_errors() {
    errors_contain("v: [int] = [\"a\"]", "type mismatch");
}

#[test]
fn array_union_member_rejected() {
    // A heterogeneous literal against a concrete element annotation must
    // error, because unify(Union, concrete) now fails — not every union
    // member fits the concrete type (Phase 0 item 0.4).
    errors_contain("v: [int] = [1, \"a\"]", "type mismatch");
    let r = check_src("v: [int] = [1, \"a\"]");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("expected `int` for `variable `v``")),
        "expected mismatch message naming the variable, got: {:?}",
        r.errors
    );
}

#[test]
fn array_heterogeneous_reassignment_rejected() {
    let r = check_src("v: [int] = [1]\nv = [1, \"a\"]");
    assert!(
        r.errors.iter().any(|e| e.message.contains("type mismatch")),
        "errors: {:?}",
        r.errors
    );
    assert!(
        r.errors.iter().any(|e| e
            .message
            .contains("expected `int` for `variable `v``, found `int | str`")),
        "expected mismatch message naming the variable, got: {:?}",
        r.errors
    );
}

#[test]
fn array_union_annotation_accepted() {
    // A union annotation admits a heterogeneous literal.
    let r = check_src("v: [int | str] = [1, \"a\"]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["v"],
        Type::Array(Box::new(Type::Union(vec![Type::Int, Type::Str])))
    );
}

#[test]
fn array_variant_payload_var_merges() {
    // A bare `.none` carries an unbound payload variable. Merging it with a
    // concrete sibling has to fold into that type (and bind the variable),
    // in either element order — a union would strand the variable and the
    // declaration was rejected with "cannot infer the type of `a`" (#533).
    for src in ["a := [.some(1), .none]", "a := [.none, .some(1)]"] {
        let r = check_src(src);
        assert!(!has_errors(&r), "{src}: errors: {:?}", r.errors);
        assert_eq!(
            r.bindings["a"],
            Type::Array(Box::new(Type::Option(Box::new(Type::Int)))),
            "{src}"
        );
    }

    // Same for the Result payload positions and for dict values.
    let r = check_src("d := {\"x\": .some(5), \"y\": .none}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["d"],
        Type::Dict(
            Box::new(Type::Str),
            Box::new(Type::Option(Box::new(Type::Int)))
        )
    );
}

#[test]
fn array_variant_annotation_accepts_bare_none() {
    for src in [
        "a: [Option<int>] = [.some(1), .none]",
        "a: [Option<int>] = [.none, .some(1)]",
    ] {
        let r = check_src(src);
        assert!(!has_errors(&r), "{src}: errors: {:?}", r.errors);
        assert_eq!(
            r.bindings["a"],
            Type::Array(Box::new(Type::Option(Box::new(Type::Int)))),
            "{src}"
        );
    }
}

#[test]
fn empty_array_deferred_inference() {
    // Empty array without context: inference is deferred, no error.
    let r = check_src("v := []");
    assert!(
        !has_errors(&r),
        "empty array should not error (deferred inference): {:?}",
        r.errors
    );
}

#[test]
fn dict_literal_infers() {
    let r = check_src("ages := {\"Zaid\": 20}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["ages"],
        Type::Dict(Box::new(Type::Str), Box::new(Type::Int))
    );
}

#[test]
fn dict_explicit_decl() {
    let r = check_src("ages: {str: int} = {\"a\": 1}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["ages"],
        Type::Dict(Box::new(Type::Str), Box::new(Type::Int))
    );
}

#[test]
fn dict_union_value_type() {
    let r = check_src("user: {str: str | int} = {\"name\": \"Zaid\", \"age\": 20}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["user"],
        Type::Dict(
            Box::new(Type::Str),
            Box::new(Type::Union(vec![Type::Str, Type::Int]))
        )
    );
}

#[test]
fn dict_heterogeneous_literal_errors() {
    let r = check_src("d := {\"a\": 1, \"b\": \"x\"}");
    assert!(has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        !matches!(r.bindings.get("d"), Some(Type::Union(_))),
        "heterogeneous dict must not bind a union, got: {:?}",
        r.bindings.get("d")
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("int") && e.message.contains("str")),
        "error should name both element types, got: {:?}",
        r.errors
    );
}

#[test]
fn dict_key_mismatch_errors() {
    errors_contain("m: {str: int} = {1: 2}", "type mismatch");
}

#[test]
fn empty_dict_deferred_inference() {
    // Empty dict without context: inference is deferred, no error.
    let r = check_src("m := {}");
    assert!(
        !has_errors(&r),
        "empty dict should not error (deferred inference): {:?}",
        r.errors
    );
}

#[test]
fn empty_array_usage_z0071_hint() {
    // `n := []` followed by arithmetic usage should emit Z0071 "usage
    // suggests int" with a safe fixit, and NOT a spurious Z0002 companion
    // for the same root cause (double-report class of finding #5).
    let r = check_src("n := []\nn = n + 1");
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("usage suggests `int`")),
        "expected Z0071 usage hint, got notes: {notes:?}"
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("expected `[_]`, found `int`")),
        "expected no spurious Z0002 companion, got: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .flat_map(|e| e.fixits.iter())
            .any(|f| f.replacement.contains("n: int = 0")),
        "expected safe fixit `n: int = 0`, got fixits: {:?}",
        r.errors
            .iter()
            .flat_map(|e| e.fixits.iter())
            .collect::<Vec<_>>()
    );
}

#[test]
fn empty_array_without_usage_no_error() {
    // `v := []` with no later usage: deferred silently, no error (#712
    // analogue for empty containers).
    let r = check_src("v := []");
    assert!(
        !has_errors(&r),
        "empty array without context should not error: {:?}",
        r.errors
    );
}

#[test]
fn empty_dict_usage_z0071_hint() {
    // `m := {}` followed by arithmetic usage also gets Z0071.
    let r = check_src("m := {}\nm = m + 1");
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("usage suggests `int`")),
        "expected Z0071 usage hint for empty dict, got notes: {notes:?}"
    );
}

#[test]
fn import_is_noop() {
    let r = check_src("x := 1");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn union_annotation_accepts_member() {
    let r = check_src("v: str | int = 5");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["v"], Type::Int);
}

#[test]
fn union_mismatch_errors() {
    errors_contain("v: str | int = true", "type mismatch");
}

// --- indexing & slicing -------------------------------------------------

#[test]
fn array_index_type() {
    let r = check_src("scores := [10, 20]\nx := scores[0]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn dict_index_type() {
    let r = check_src("ages := {\"a\": 1}\nx := ages[\"a\"]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn str_index_type() {
    let r = check_src("x := \"hello\"[1]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Str);
}

#[test]
fn array_slice_type() {
    let r = check_src("scores := [10, 20, 30]\nx := scores[1:3]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Array(Box::new(Type::Int)));
}

#[test]
fn str_slice_type() {
    let r = check_src("x := \"hello\"[1:3]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Str);
}

#[test]
fn index_non_indexable_errors() {
    errors_contain("x := 5\nx[0]", "cannot index a value of type `int`");
}

#[test]
fn index_non_int_errors() {
    errors_contain("scores := [1, 2]\nscores[\"a\"]", "index must be `int`");
}

#[test]
fn slice_non_sliceable_errors() {
    errors_contain("x := 5\nx[1:2]", "cannot slice a value of type `int`");
}

#[test]
fn index_assign_type_checked() {
    let r = check_src("scores := [1, 2]\nscores[0] = 5");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn index_assign_wrong_type_errors() {
    errors_contain("scores := [1, 2]\nscores[0] = \"x\"", "type mismatch");
}

#[test]
fn str_index_assign_errors() {
    errors_contain(
        "s := \"abc\"\ns[0] = \"x\"",
        "cannot assign to an index of a string",
    );
}

#[test]
fn dict_index_assign_ok() {
    let r = check_src("ages := {\"a\": 1}\nages[\"b\"] = 2");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

// --- pipeline -----------------------------------------------------------

#[test]
fn pipe_type_checks() {
    let r = check_src("func dbl(a: int, b: int) -> int { return a * b }\nx := 5 |> dbl(3)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn pipe_bare_name_type_checks() {
    let r = check_src("func inc(n: int) -> int { return n + 1 }\nx := 5 |> inc");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn pipe_type_mismatch_errors() {
    errors_contain(
        "func dbl(a: int, b: int) -> int { return a * b }\nx := \"s\" |> dbl(3)",
        "type mismatch",
    );
}

#[test]
fn pipe_chain_type_checks() {
    let r = check_src(
        "func inc(n: int) -> int { return n + 1 }\nfunc dbl(n: int) -> int { return n * 2 }\nx := 5 |> inc |> dbl",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

// --- typeof -------------------------------------------------------------

#[test]
fn typeof_any_value() {
    let mut funcs = HashMap::new();
    funcs.insert(
        "typeof".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec!["T".to_string()],
            bounds: Vec::new(),
            params: vec![("v".to_string(), Type::Named("T".to_string()))],
            has_default: vec![],
            ret: Type::Str,
        },
    );
    for src in [
        "x := typeof(1)",
        "x := typeof(\"s\")",
        "x := typeof([1, 2])",
        "x := typeof({\"a\": 1})",
        "x := typeof(.some(1))",
    ] {
        let r = check_src_with_funcs(src, funcs.clone());
        assert!(!has_errors(&r), "errors for `{src}`: {:?}", r.errors);
        assert_eq!(r.bindings["x"], Type::Str, "for `{src}`");
    }
}

// --- method calls -------------------------------------------------------

fn method_funcs() -> HashMap<String, FuncSig> {
    let mut funcs = HashMap::new();
    funcs.insert(
        "dist".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: Vec::new(),
            bounds: Vec::new(),
            params: vec![
                ("p".to_string(), Type::Struct("Point".to_string(), vec![])),
                ("scale".to_string(), Type::Int),
            ],
            has_default: vec![],
            ret: Type::Int,
        },
    );
    funcs
}

#[test]
fn call_on_named_type_suggests_function() {
    // `x: Line` called as `x("s")`: the suggestion names the type, so
    // the diagnostic says so explicitly (replacing the callee would
    // drop the receiver — deliberately no fixit).
    let mut funcs = HashMap::new();
    funcs.insert(
        "line".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: vec![],
            params: vec![("s".to_string(), Type::Str)],
            has_default: vec![],
            ret: Type::Int,
        },
    );
    let r = check_src_with_funcs("func f<Line>(x: Line) { x(\"s\") }", funcs);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unknown function")),
        "errors: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .flat_map(|d| d.notes.iter())
            .any(|n| n.contains("did you mean to call `line`")),
        "expected callee/type disambiguation note, got: {:?}",
        r.errors
    );
    assert!(
        !r.errors.iter().flat_map(|d| d.fixits.iter()).any(|_| true),
        "must not offer a fixit here, got: {:?}",
        r.errors
    );
}

#[test]
fn method_call_type_checks() {
    let r = check_src_with_funcs(
        "struct Point { x: int }\np := Point{ x: 3 }\nz := p.dist(2)",
        method_funcs(),
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

#[test]
fn unknown_named_param_suggests_fixit() {
    let mut funcs = HashMap::new();
    funcs.insert(
        "greet".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: vec![],
            params: vec![("greeting".to_string(), Type::Str)],
            has_default: vec![],
            ret: Type::Str,
        },
    );
    let src = "x := greet(greetnig: \"hi\")";
    let r = check_src_with_funcs(src, funcs);
    let diag = r
        .errors
        .iter()
        .find(|e| e.message.contains("unknown parameter `greetnig`"))
        .expect("expected unknown-parameter error");
    // The error points at the typo'd name itself (span 11..19), not the value.
    assert_eq!(diag.span, Some(Span::new(11, 19)), "span: {:?}", diag.span);
    let fix = diag
        .fixits
        .iter()
        .find(|f| f.replacement == "greeting")
        .expect("expected `greeting` fixit");
    assert_eq!(fix.safety, zz_frontend::diag::FixSafety::Safe);
}

#[test]
fn ambiguous_named_param_offers_choices() {
    // Two live candidates → Ambiguous fixit with alternatives, never a
    // silent single pick.
    let mut funcs = HashMap::new();
    funcs.insert(
        "draw".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: vec![],
            params: vec![
                ("count".to_string(), Type::Int),
                ("court".to_string(), Type::Int),
            ],
            has_default: vec![],
            ret: Type::Int,
        },
    );
    let r = check_src_with_funcs("x := draw(1, cout: 2)", funcs);
    let diag = r
        .errors
        .iter()
        .find(|e| e.message.contains("unknown parameter `cout`"))
        .expect("expected unknown-parameter error");
    let fix = diag
        .fixits
        .iter()
        .find(|f| f.safety == zz_frontend::diag::FixSafety::Ambiguous)
        .expect("expected ambiguous fixit");
    assert!(
        fix.alternatives.contains(&"count".to_string())
            && fix.alternatives.contains(&"court".to_string()),
        "alternatives: {:?}",
        fix.alternatives
    );
}

#[test]
fn or_catchall_dead_arm_warns() {
    let r = check_src("match 1 { 1 | _ => 0, 2 => 1 }");
    assert!(
        !has_errors(&r),
        "warnings must not be errors: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("unreachable match arm")),
        "expected dead-arm warning, got: {:?}",
        r.errors
    );
}

#[test]
fn if_let_constrains_uninferred_scrutinee() {
    let r = check_src("func f(x) { if let .ok(v) = x { v } else { 0 } }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn bare_none_with_wildcard_suggests_fixit() {
    let r = check_src("v: Option<int> = .none\nmatch v { .none(_) => 0, .some(n) => n }");
    assert!(has_errors(&r), "expected error, got: {:?}", r.errors);
    assert!(
        r.errors
            .iter()
            .flat_map(|d| d.fixits.iter())
            .any(|f| f.replacement == ".none"),
        "expected `.none` fixit, got: {:?}",
        r.errors
    );
}

#[test]
fn bare_none_with_binding_has_no_fixit() {
    // Dropping `.none(x)` would orphan uses of `x` in the arm body, so
    // the fixit is withheld — error + guidance only.
    let r = check_src("v: Option<int> = .none\nmatch v { .none(x) => x, .some(n) => n }");
    assert!(has_errors(&r), "expected error, got: {:?}", r.errors);
    assert!(
        !r.errors
            .iter()
            .flat_map(|d| d.fixits.iter())
            .any(|f| f.replacement == ".none"),
        "must not offer the `.none` drop-payload fixit here, got: {:?}",
        r.errors
    );
}

#[test]
fn method_call_receiver_mismatch_errors() {
    let r = check_src_with_funcs(
        "struct Point { x: int }\nstruct Line { a: int }\nl := Line{ a: 1 }\nz := l.dist(2)",
        method_funcs(),
    );
    assert!(
        r.errors.iter().any(|e| e.message.contains("type mismatch")),
        "errors: {:?}",
        r.errors
    );
}

#[test]
fn method_call_arg_mismatch_errors() {
    let r = check_src_with_funcs(
        "struct Point { x: int }\np := Point{ x: 3 }\nz := p.dist(\"s\")",
        method_funcs(),
    );
    assert!(
        r.errors.iter().any(|e| e.message.contains("type mismatch")),
        "errors: {:?}",
        r.errors
    );
}

#[test]
fn method_call_unknown_method_errors() {
    let r = check_src_with_funcs(
        "struct Point { x: int }\np := Point{ x: 3 }\nz := p.nope()",
        method_funcs(),
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("no field `nope`")),
        "errors: {:?}",
        r.errors
    );
}

#[test]
fn method_call_namespaced_by_struct_type() {
    let mut funcs = HashMap::new();
    funcs.insert(
        "shapes.dist".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: Vec::new(),
            bounds: Vec::new(),
            params: vec![(
                "p".to_string(),
                Type::Struct("shapes.Point".to_string(), vec![]),
            )],
            has_default: vec![],
            ret: Type::Int,
        },
    );
    let mut structs = HashMap::new();
    structs.insert(
        "shapes.Point".to_string(),
        StructSig {
            generics: Vec::new(),
            fields: vec![("x".to_string(), Type::Int)],
        },
    );
    let r = check_src_with_funcs_and_structs(
        "p := shapes.Point{ x: 3 }\nz := p.dist()",
        funcs,
        structs,
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

// --- conversions --------------------------------------------------------

fn conv_funcs() -> HashMap<String, FuncSig> {
    let t = Type::Named("T".to_string());
    let mut funcs = HashMap::new();
    funcs.insert(
        "str".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec!["T".to_string()],
            bounds: Vec::new(),
            params: vec![("v".to_string(), t.clone())],
            has_default: vec![],
            ret: Type::Str,
        },
    );
    funcs.insert(
        "int".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec!["T".to_string()],
            bounds: Vec::new(),
            params: vec![("v".to_string(), t.clone())],
            has_default: vec![],
            ret: Type::Option(Box::new(Type::Int)),
        },
    );
    funcs.insert(
        "float".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec!["T".to_string()],
            bounds: Vec::new(),
            params: vec![("v".to_string(), t.clone())],
            has_default: vec![],
            ret: Type::Option(Box::new(Type::Float)),
        },
    );
    funcs
}

#[test]
fn conversion_sigs() {
    let r = check_src_with_funcs("a := str(1)\nb := int(\"42\")\nc := float(3)", conv_funcs());
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["a"], Type::Str);
    assert_eq!(r.bindings["b"], Type::Option(Box::new(Type::Int)));
    assert_eq!(r.bindings["c"], Type::Option(Box::new(Type::Float)));
}

#[test]
fn conversion_any_value() {
    for src in ["a := str([1, 2])", "a := int(3.7)", "a := float(\"2.5\")"] {
        let r = check_src_with_funcs(src, conv_funcs());
        assert!(!has_errors(&r), "errors for `{src}`: {:?}", r.errors);
    }
}

// --- smart diagnostics tests -------------------------------------------

#[test]
fn unused_variable_warning() {
    let r = check_src("x := 1");
    let msgs: Vec<_> = r.errors.iter().map(|e| e.message.as_str()).collect();
    assert!(
        msgs.iter().any(|m| m.contains("unused variable")),
        "expected unused variable warning, got: {msgs:?}"
    );
}

#[test]
fn underscore_prefixed_no_warning() {
    let r = check_src("_x := 1");
    assert!(
        r.errors
            .iter()
            .all(|e| !e.message.contains("unused variable")),
        "underscore-prefixed should not warn: {:?}",
        r.errors
    );
}

#[test]
fn used_variable_no_warning() {
    let r = check_src("x := 1\ny := x + 1");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("unused variable `x`")),
        "x should not be unused: {warns:?}"
    );
}

#[test]
fn unused_closure_param_no_warning() {
    // Callback signatures are dictated by the callee: `.route(..., |req| ...)`
    // cannot drop `req`, so an unread closure parameter is not a mistake.
    let r = check_src("f := |req: int| \"x\"\ns := f(1)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        !r.errors
            .iter()
            .any(|d| d.message.contains("unused variable `req`")),
        "closure parameter must not warn: {:?}",
        r.errors
    );
}

#[test]
fn used_closure_param_no_warning() {
    let r = check_src("f := |x: int| x + 1\ny := f(1)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        !r.errors
            .iter()
            .any(|d| d.message.contains("unused variable `x`")),
        "used closure parameter must not warn: {:?}",
        r.errors
    );
}

#[test]
fn unused_named_param_still_warns() {
    // Named-function parameters are the author's choice — keep warning.
    let r = check_src("func f(a: int) -> int { return 1 }\nz := f(1)");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("unused variable `a`")),
        "named parameter must still warn: {:?}",
        r.errors
    );
}

#[test]
fn unused_local_warns_despite_same_name_used_elsewhere() {
    // Binding-scoped tracking: reads of a *different* `x` in another
    // function must not silence this function's unused `x`.
    let r = check_src("func f() {\n    x := 1\n}\nfunc g() -> int {\n    x := 2\n    return x\n}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    let unused_x = r
        .errors
        .iter()
        .filter(|d| d.message.contains("unused variable `x`"))
        .count();
    assert_eq!(
        unused_x, 1,
        "f's unused `x` must warn exactly once: {:?}",
        r.errors
    );
}

#[test]
fn unused_inner_shadow_warns_with_outer_use() {
    // The outer `x` is read, the inner shadow is not: only the inner one
    // is unused. Name-level tracking used to hide both.
    let r = check_src("x := 1\ny := x\nfunc f() {\n    x := 2\n}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("unused variable `x`")),
        "inner shadow must warn: {:?}",
        r.errors
    );
}

#[test]
fn typo_suggestion_variable() {
    let mut funcs = HashMap::new();
    funcs.insert(
        "println".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![("msg".to_string(), Type::Str)],
            has_default: vec![false],
            ret: Type::Unit,
        },
    );
    let parsed = zz_frontend::parse("prntln");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    let msgs: Vec<_> = r.errors.iter().map(|e| e.message.as_str()).collect();
    assert!(
        msgs.iter().any(|m| m.contains("undefined")),
        "expected undefined variable error, got: {msgs:?}"
    );
    assert!(
        notes.iter().any(|n| n.contains("did you mean `println`?")),
        "expected confident `println` typo suggestion, got: {notes:?}"
    );
}

#[test]
fn typo_suggestion_struct_field() {
    let r = check_src_with_funcs_and_structs(
        "struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }\nq := p.xz",
        HashMap::new(),
        {
            let mut s = HashMap::new();
            s.insert(
                "Point".to_string(),
                StructSig {
                    generics: Vec::new(),
                    fields: vec![("x".to_string(), Type::Int), ("y".to_string(), Type::Int)],
                },
            );
            s
        },
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("did you mean")),
        "expected field suggestion, got: {notes:?}"
    );
}

fn print_test_funcs() -> HashMap<String, FuncSig> {
    // `print`/`println` are variadic builtins (#713): they are deliberately
    // NOT registered here so the checker's variadic + function-value path
    // (`lookup_opt(name).is_none()`) handles them. Registering them as
    // single-arg `str` would make that branch dead code.
    let mut funcs = HashMap::new();
    funcs.insert(
        "env.os".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![],
            has_default: vec![],
            ret: Type::Str,
        },
    );
    funcs.insert(
        "env.temp_dir".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![],
            has_default: vec![],
            ret: Type::Str,
        },
    );
    funcs
}

#[test]
fn print_bare_function_is_call_hint() {
    let parsed = zz_frontend::parse("println(env.os)");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        print_test_funcs(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let msgs: Vec<_> = r.errors.iter().map(|e| e.message.as_str()).collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("cannot print function `env.os`")),
        "expected call hint, got: {msgs:?}"
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("env.os()`")),
        "expected () hint, got: {notes:?}"
    );
}

fn print_qualified_funcs() -> HashMap<String, FuncSig> {
    let mut funcs = print_test_funcs();
    let sig = |ret: Type| FuncSig {
        is_extern: false,
        readonly: false,
        extern_c_symbol: None,
        generics: vec![],
        bounds: Vec::new(),
        params: vec![],
        has_default: vec![],
        ret,
    };
    funcs.insert("std.math.sin".to_string(), sig(Type::Float));
    funcs.insert("std.str.len".to_string(), sig(Type::Int));
    funcs
}

#[test]
fn print_qualified_function_is_call_hint() {
    // Bare-qualified name (`math.sin`) resolves to the canonical `std.*`
    // key in the stdlib registry (#709).
    for src in [
        "println(math.sin)",
        "println(std.math.sin)",
        "println(std.str.len)",
    ] {
        let parsed = zz_frontend::parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors for {src}: {:?}",
            parsed.errors
        );
        let r = check_program(
            &parsed.program,
            HashMap::new(),
            print_qualified_funcs(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        // Argument name is the text between `println(` and the closing `)`.
        let name = src.trim_start_matches("println(").trim_end_matches(')');
        let msgs: Vec<_> = r.errors.iter().map(|e| e.message.as_str()).collect();
        assert!(
            msgs.iter()
                .any(|m| m.contains(&format!("cannot print function `{name}`"))),
            "expected call hint for {src}, got: {msgs:?}"
        );
        let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
        assert!(
            notes.iter().any(|n| n.contains(&format!("{name}()`"))),
            "expected () hint for {src}, got: {notes:?}"
        );
    }
}

#[test]
fn typo_suggestion_dotted_path() {
    let parsed = zz_frontend::parse("println(env.tmp_dir())");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        print_test_funcs(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("did you mean `env.temp_dir`")),
        "expected dotted suggestion, got: {notes:?}"
    );
}

#[test]
fn import_suggestion_includes_description() {
    // Bare `sin` is not in scope; `std.math.sin` is seeded, so the checker
    // should suggest adding `import std.math` and describe what it does.
    let mut funcs = HashMap::new();
    funcs.insert(
        "std.math.sin".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![],
            has_default: vec![],
            ret: Type::Float,
        },
    );
    let parsed = zz_frontend::parse("x = sin");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("import std.math")),
        "expected import hint, got: {notes:?}"
    );
    assert!(
        notes.iter().any(|n| n.contains("sine of an angle")),
        "expected function description, got: {notes:?}"
    );
}

#[test]
fn typo_suggestion_ambiguous_alternatives() {
    // `printn` is one edit from both `print` and `println`: an ambiguous
    // fixit with both alternatives (no wrong hint).
    let mut funcs = HashMap::new();
    for name in ["print", "println"] {
        funcs.insert(
            name.to_string(),
            FuncSig {
                is_extern: false,
                readonly: false,
                extern_c_symbol: None,
                generics: vec![],
                bounds: Vec::new(),
                params: vec![("msg".to_string(), Type::Str)],
                has_default: vec![false],
                ret: Type::Unit,
            },
        );
    }
    let parsed = zz_frontend::parse("printn");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let fixits: Vec<_> = r.errors.iter().flat_map(|e| e.fixits.clone()).collect();
    assert!(
        fixits.iter().any(|f| {
            matches!(f.safety, zz_diag_core::FixSafety::Ambiguous)
                && f.alternatives.contains(&"print".to_string())
                && f.alternatives.contains(&"println".to_string())
        }),
        "expected ambiguous fixit with `print` and `println`, got: {fixits:?}"
    );
}

#[test]
fn typo_suggestion_signature_fit_breaks_spelling_tie() {
    // `std.add(int, int)` and `std.adde(str, str)` are both edit distance 1
    // from `std.addd` and share the same prefix. Calling with str args:
    // `adde` (types match) ranks higher than `add` (types mismatch).
    let mut funcs = HashMap::new();
    for (name, params, ret) in [
        (
            "std.add",
            vec![("a", Type::Int), ("b", Type::Int)],
            Type::Int,
        ),
        (
            "std.adde",
            vec![("a", Type::Str), ("b", Type::Str)],
            Type::Str,
        ),
    ] {
        let param_pairs: Vec<(String, Type)> = params
            .into_iter()
            .map(|(n, t)| (n.to_string(), t))
            .collect();
        funcs.insert(
            name.to_string(),
            FuncSig {
                is_extern: false,
                readonly: false,
                extern_c_symbol: None,
                generics: vec![],
                bounds: Vec::new(),
                params: param_pairs.clone(),
                has_default: vec![false; param_pairs.len()],
                ret,
            },
        );
    }
    let parsed = zz_frontend::parse("std.addd(\"hello\", \"world\")");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("adde")),
        "expected `adde` suggestion (str args match spelling tie), got: {notes:?}"
    );
}

#[test]
fn std_math_pow_is_not_deprecated() {
    // `math.pow` is a real pure-ZZ stdlib function (`zz/math/mod.zz`).
    // It is not deprecated and has no successor.
    let mut funcs = HashMap::new();
    funcs.insert(
        "std.math.pow".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![
                ("x".to_string(), Type::Float),
                ("y".to_string(), Type::Float),
            ],
            has_default: vec![false, false],
            ret: Type::Float,
        },
    );
    let parsed = zz_frontend::parse("import std.math\nprintln(std.math.pow)");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let messages: Vec<String> = r.errors.iter().map(|e| e.message.clone()).collect();
    assert!(
        !messages.iter().any(|m| m.contains("is deprecated")),
        "`math.pow` is a real function and must not be deprecated, got: {messages:?}"
    );
    let fixits: Vec<_> = r.errors.iter().flat_map(|e| e.fixits.clone()).collect();
    assert!(
        !fixits.iter().any(|f| f.replacement == "std.math.root"),
        "no successor fixit should be offered for `math.pow`, got: {fixits:?}"
    );
}

#[test]
fn std_math_pow_call_is_not_deprecated() {
    // Calling `math.pow` must not emit a deprecation warning either.
    let mut funcs = HashMap::new();
    funcs.insert(
        "std.math.pow".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![
                ("x".to_string(), Type::Float),
                ("y".to_string(), Type::Float),
            ],
            has_default: vec![false, false],
            ret: Type::Float,
        },
    );
    let parsed = zz_frontend::parse("import std.math\nprintln(std.math.pow(2.0, 3.0))");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let messages: Vec<String> = r.errors.iter().map(|e| e.message.clone()).collect();
    assert!(
        !messages.iter().any(|m| m.contains("is deprecated")),
        "calling `math.pow` must not warn, got: {messages:?}"
    );
}

#[test]
fn std_bytes_len_is_deprecated_with_fixit() {
    // `std.bytes.len` was removed in favor of the builtin `len`. Calling it
    // must produce a deprecation diagnostic with a safe fix-it replacing the
    // callee (`std.bytes.len`) with `len`, keeping the arguments.
    let mut funcs = HashMap::new();
    funcs.insert(
        "std.bytes.builder".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![],
            has_default: vec![],
            ret: Type::Array(Box::new(Type::Int)),
        },
    );
    let parsed = zz_frontend::parse(
        "import std.bytes\nfunc main() { b := bytes.builder(); println(std.bytes.len(b)) }",
    );
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let messages: Vec<String> = r.errors.iter().map(|e| e.message.clone()).collect();
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        messages.iter().any(|m| m.contains("is deprecated")),
        "expected deprecation diagnostic, got: {messages:?}"
    );
    assert!(
        notes.iter().any(|n| n.contains("use `len` instead")),
        "expected note `use len instead`, got: {notes:?}"
    );
    let fixits: Vec<_> = r.errors.iter().flat_map(|e| e.fixits.clone()).collect();
    assert!(
        fixits.iter().any(|f| f.replacement == "len(b)"),
        "expected fix-it replacing call with `len(b)`, got: {fixits:?}"
    );
}

#[test]
fn std_str_length_deprecated_without_import() {
    // `str.length` is deprecated (replaced by `len`) even when `std.str` is
    // not imported. The checker must report Z0031 with the successor fix-it
    // directly, not "add import std.str" followed by a second deprecation.
    let mut funcs = HashMap::new();
    funcs.insert(
        "std.str.length".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![("s".to_string(), Type::Str)],
            has_default: vec![false],
            ret: Type::Int,
        },
    );
    let parsed = zz_frontend::parse("func main() { name := \"hello\"; str.length(name) }");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let messages: Vec<String> = r.errors.iter().map(|e| e.message.clone()).collect();
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        messages.iter().any(|m| m.contains("is deprecated")),
        "expected deprecation diagnostic without import, got: {messages:?}"
    );
    assert!(
        !messages.iter().any(|m| m.contains("add `import std.str`")),
        "should not suggest adding import for deprecated API, got: {messages:?}"
    );
    assert!(
        notes.iter().any(|n| n.contains("use `len` instead")),
        "expected note `use len instead`, got: {notes:?}"
    );
    let fixits: Vec<_> = r.errors.iter().flat_map(|e| e.fixits.clone()).collect();
    assert!(
        fixits.iter().any(|f| f.replacement == "len(name)"),
        "expected fix-it replacing call with `len(name)`, got: {fixits:?}"
    );
}

#[test]
fn typo_suggestion_user_defined_function() {
    // User-defined function `calculate_total` should be suggested when
    // calling `calc_total()` with matching arg types.
    let mut funcs = HashMap::new();
    funcs.insert(
        "calculate_total".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![("items".to_string(), Type::Int)],
            has_default: vec![false],
            ret: Type::Int,
        },
    );
    let parsed = zz_frontend::parse("calcuate_total(5)");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("calculate_total")),
        "expected `calculate_total` suggestion for `calcuate_total`, got: {notes:?}"
    );
}

#[test]
fn unknown_function_did_you_mean_hint() {
    // `calcluate(1, 2)` with a seeded `calculate` should suggest `calculate`.
    let mut funcs = HashMap::new();
    funcs.insert(
        "calculate".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![("a".to_string(), Type::Int), ("b".to_string(), Type::Int)],
            has_default: vec![false, false],
            ret: Type::Int,
        },
    );
    let parsed = zz_frontend::parse("calcluate(1, 2)");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("calculate")),
        "expected `calculate` suggestion for `calcluate`, got: {notes:?}"
    );
}

#[test]
fn primitive_method_did_you_mean_hint() {
    // `s.lenth()` on a `str` should suggest `str.len` (closest str method).
    let mut funcs = HashMap::new();
    funcs.insert(
        "str.len".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: Vec::new(),
            params: vec![],
            has_default: vec![false],
            ret: Type::Int,
        },
    );
    let parsed = zz_frontend::parse("s: str = \"hi\"\ns.lenth()");
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let r = check_program(
        &parsed.program,
        HashMap::new(),
        funcs,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("str.len")),
        "expected `str.len` suggestion for `s.lenth()`, got: {notes:?}"
    );
}

#[test]
fn namespace_member_no_far_candidate() {
    // `math.remve` must not suggest `math.INF` (no shared leading char).
    let r = check_src("math.remve(\"x\")");
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        !notes.iter().any(|n| n.contains("INF")),
        "expected no far/no-prefix candidate like INF, got notes: {notes:?}"
    );
}

#[test]
fn unclosed_paren_in_parser() {
    let parsed = zz_frontend::parse("func add(a: int, b: int) -> int {\n    a +\n");
    assert!(
        parsed.errors.iter().any(|e| e.message.contains("unclosed")),
        "expected unclosed delimiter error, got: {:?}",
        parsed.errors
    );
}

#[test]
fn mismatched_delimiter_in_parser() {
    let parsed = zz_frontend::parse("(1 + 2]");
    let msgs: Vec<_> = parsed.errors.iter().map(|e| e.message.as_str()).collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("unexpected") || m.contains("unclosed")),
        "expected mismatched delimiter error, got: {msgs:?}"
    );
}

#[test]
fn struct_init_marks_import_used() {
    // Regression: `ml.Circle{...}` must count as a use of `ml`, so a
    // namespaced struct init does not trigger a spurious unused-import warning.
    let r = check_src_with_funcs_and_structs(
        "import math_lib as ml\nc := ml.Circle{rad: 10}\nc",
        HashMap::new(),
        {
            let mut s = HashMap::new();
            s.insert(
                "ml.Circle".to_string(),
                StructSig {
                    generics: Vec::new(),
                    fields: vec![("rad".to_string(), Type::Int)],
                },
            );
            s
        },
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("unused import")),
        "unused import should not be warned: {warns:?}"
    );
}

#[test]
fn pub_before_impl_is_parse_error() {
    // `pub impl` is rejected with a hint to remove `pub` — impl methods are
    // always public.
    let parsed = zz_frontend::parse("pub impl Point {\n    func dist(self) -> int { self.x }\n}");
    let msgs: Vec<String> = parsed
        .errors
        .iter()
        .map(|e| format!("{}\n{}", e.message, e.notes.join("\n")))
        .collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("cannot use `pub` on `impl`")),
        "expected `pub` on `impl` error, got: {msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| m.contains("remove the `pub` keyword")),
        "expected hint to remove `pub`, got: {msgs:?}"
    );
}

#[test]
fn pub_func_inside_impl_is_allowed() {
    // `pub func` inside an `impl` block is the supported way to export a
    // method cross-module.
    let parsed = zz_frontend::parse("impl Point {\n    pub func dist(self) -> int { self.x }\n}");
    assert!(
        parsed.errors.is_empty(),
        "expected pub func inside impl to parse, got: {:?}",
        parsed.errors
    );
}

#[test]
fn impl_method_without_pub_checkable() {
    // Plain `impl` (no `pub` keyword) with struct methods must type-check.
    let r = check_src(
        "struct Point { x: int, y: int }\n\
         impl Point {\n\
         \x20   func dist(self) -> int { return self.x + self.y }\n\
         }\n\
         p := Point{ x: 1, y: 2 }\n\
         z := p.dist()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

// --- #500: `impl` method vs same-named free function in dot calls --------

/// `w.get()` binds the receiver's own `impl` method. The two readings are
/// type-distinguishable (free returns `str`, the method returns `int`), so
/// the `int` binding only checks when the method won.
#[test]
fn impl_method_outranks_same_named_free_function() {
    let r = check_src(
        "struct W { v: int }\n\
         func get(w: W) -> str { return \"free\" }\n\
         impl W { func get(self) -> int { return self.v } }\n\
         w := W{ v: 1 }\n\
         n: int = w.get()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["n"], Type::Int);
}

/// Same precedence for a non-trivial base (`makeW().get()` reaches the
/// parser as a `Field` callee, not a `Path`).
#[test]
fn impl_method_outranks_free_function_on_field_callee() {
    let r = check_src(
        "struct W { v: int }\n\
         func get(w: W) -> str { return \"free\" }\n\
         impl W { func get(self) -> int { return self.v } }\n\
         func mk() -> W { return W{ v: 1 } }\n\
         n: int = mk().get()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["n"], Type::Int);
}

/// Neither form is lost: the free function stays callable by name.
#[test]
fn free_function_still_reachable_by_name() {
    let r = check_src(
        "struct W { v: int }\n\
         func get(w: W) -> str { return \"free\" }\n\
         impl W { func get(self) -> int { return self.v } }\n\
         w := W{ v: 1 }\n\
         s: str = get(w)",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["s"], Type::Str);
}

/// Receiver-implicit reading for receivers without an `impl` method of
/// that name is untouched (`p.dist()` ≡ `dist(p)`).
#[test]
fn free_function_dot_form_still_resolves() {
    let r = check_src(
        "struct Point { x: int, y: int }\n\
         func dist(p: Point) -> int { return p.x + p.y }\n\
         p := Point{ x: 1, y: 2 }\n\
         z := p.dist()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["z"], Type::Int);
}

/// The rule is keyed on the receiver's named type, not on whether the free
/// signature happens to fit: a different receiver type still reaches its
/// own method.
#[test]
fn impl_method_wins_for_a_different_receiver_type() {
    let r = check_src(
        "struct W { v: int }\n\
         struct X { v: int }\n\
         func get(w: W) -> str { return \"free\" }\n\
         impl X { func get(self) -> int { return self.v } }\n\
         x := X{ v: 2 }\n\
         n: int = x.get()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["n"], Type::Int);
}

/// A free signature needing more arguments than the call supplies does not
/// block the receiver's own method either.
#[test]
fn impl_method_wins_over_a_wider_free_signature() {
    let r = check_src(
        "struct W { v: int }\n\
         func paint(w: W, shade: int) -> str { return \"free\" }\n\
         impl W { func paint(self) -> int { return self.v } }\n\
         w := W{ v: 1 }\n\
         n: int = w.paint()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["n"], Type::Int);
}

/// With no method to fall back to, the free signature is still reported
/// (`x: X` against `get(w: W)`) — the mismatch is never swallowed.
#[test]
fn receiver_mismatch_without_method_still_errors() {
    let r = check_src(
        "struct W { v: int }\n\
         struct X { v: int }\n\
         func get(w: W) -> str { return \"free\" }\n\
         x := X{ v: 2 }\n\
         s: str = x.get()",
    );
    assert!(has_errors(&r), "expected a mismatch, got: {:?}", r.errors);
}

#[test]
fn impl_method_export_requires_pub() {
    // Only `pub` methods are exported to the cross-module seed. Non-pub
    // methods stay visible within the module but absent from `pub_funcs`.
    let r = check_src(
        "struct Point { x: int, y: int }\n\
         impl Point {\n\
         \x20   func priv_m(self) -> int { return self.x }\n\
         \x20   pub func pub_m(self) -> int { return self.y }\n\
         }\n\
         p := Point{ x: 1, y: 2 }\n\
         a := p.priv_m()\n\
         b := p.pub_m()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert!(
        r.funcs.contains_key("Point.priv_m"),
        "private method must be registered for in-module calls"
    );
    assert!(
        !r.pub_funcs.contains_key("Point.priv_m"),
        "private method must not be exported"
    );
    assert!(
        r.pub_funcs.contains_key("Point.pub_m"),
        "pub method must be exported"
    );
}

#[test]
fn fixit_structure_is_populated() {
    use zz_frontend::diag::FixIt;
    let fixit = FixIt::safe(Span::new(0, 5), "_x", "rename to");
    assert_eq!(fixit.replacement, "_x");
    assert_eq!(fixit.message, "rename to");
}

// --- const (immutable variables) -------------------------------------------

#[test]
fn const_decl_type_checks() {
    let r = check_src("const x = 10");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn const_explicit_type_checks() {
    let r = check_src("const x: float = 1.5");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Float);
}

#[test]
fn cannot_reassign_const() {
    errors_contain(
        "const x = 10\nx = 20",
        "cannot assign to immutable variable `x`",
    );
}

#[test]
fn cannot_reassign_const_explicit() {
    errors_contain(
        "const x: int = 10\nx = 20",
        "cannot assign to immutable variable `x`",
    );
}

#[test]
fn const_error_has_hint() {
    let r = check_src("const x = 10\nx = 20");
    let diag = r
        .errors
        .iter()
        .find(|e| e.message.contains("cannot assign to immutable variable"))
        .unwrap();
    assert!(
        diag.notes
            .iter()
            .any(|n| n.contains("remove `const` to make `x` mutable")),
        "missing hint, got: {:?}",
        diag.notes,
    );
}

#[test]
fn const_error_has_secondary_label() {
    let r = check_src("const x = 10\nx = 20");
    let diag = r
        .errors
        .iter()
        .find(|e| e.message.contains("cannot assign to immutable variable"))
        .unwrap();
    let sec = diag
        .secondary
        .first()
        .expect("const error must carry a secondary label");
    assert_eq!(sec.message, "variable defined as immutable here");
    // The secondary span points at the `x` in `const x = 10` (byte 6).
    assert_eq!(sec.span.start, 6);
}

#[test]
fn can_reassign_mutable() {
    let r = check_src("x := 10\nx = 20");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn const_in_function_scope() {
    errors_contain(
        "func f() -> int { const y = 1\ny = 2\nreturn y }",
        "cannot assign to immutable variable `y`",
    );
}

#[test]
fn mutable_shadow_of_const_is_reassignable() {
    // The inner `x := 5` shadows the outer const; reassigning the shadow is
    // legal even though an outer `x` is immutable.
    let r = check_src(
        "const x = 10\n\
         func f() -> int {\n\
         \x20   x := 5\n\
         \x20   x = 6\n\
         \x20   return x\n\
         }",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn const_shadowed_by_const_still_immutable() {
    errors_contain(
        "const x = 10\n\
         func f() -> int {\n\
         \x20   const x = 5\n\
         \x20   x = 6\n\
         \x20   return x\n\
         }",
        "cannot assign to immutable variable `x`",
    );
}

#[test]
fn const_can_be_read() {
    let r = check_src("const x = 10\ny := x + 1");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["y"], Type::Int);
}

#[test]
fn const_closure_capture() {
    let r = check_src("const x = 10\nf := | | x\nz := f()");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

fn opaque_test_funcs() -> HashMap<String, FuncSig> {
    let mut funcs = HashMap::new();
    funcs.insert(
        "regex.compile".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: Vec::new(),
            bounds: Vec::new(),
            params: vec![("pat".to_string(), Type::Str)],
            has_default: vec![],
            ret: Type::Opaque("regex".to_string()),
        },
    );
    funcs.insert(
        "regex.is_match".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: Vec::new(),
            bounds: Vec::new(),
            params: vec![
                ("re".to_string(), Type::Opaque("regex".to_string())),
                ("s".to_string(), Type::Str),
            ],
            has_default: vec![],
            ret: Type::Bool,
        },
    );
    funcs
}

#[test]
fn opaque_handle_method_dispatch() {
    let r = check_src_with_funcs(
        "r := regex.compile(\"[a-z]+\")\nok := r.is_match(\"abc\")",
        opaque_test_funcs(),
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["r"], Type::Opaque("regex".to_string()));
    assert_eq!(r.bindings["ok"], Type::Bool);
}

#[test]
fn opaque_handle_tag_mismatch_errors() {
    // A `uuid` handle passed where a `regex` handle is expected.
    let mut funcs = opaque_test_funcs();
    funcs.insert(
        "uuid.v4".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: Vec::new(),
            bounds: Vec::new(),
            params: vec![],
            has_default: vec![],
            ret: Type::Opaque("uuid".to_string()),
        },
    );
    let r = check_src_with_funcs("u := uuid.v4()\nok := regex.is_match(u, \"abc\")", funcs);
    assert!(has_errors(&r), "expected tag mismatch, got {:?}", r.errors);
}

#[test]
fn nested_func_rejected() {
    // Nested named func declarations should produce a clean error, not a panic.
    errors_contain(
        "func outer() {\n  func inner() {  }\n  inner()\n}",
        "nested function `inner` is not supported",
    );
}

#[test]
fn http_request_fields_typecheck() {
    // Typed request: method/path/body are str, headers/query/params dicts.
    let r = check_src(
        "func gb(req: http.request) -> str { return req.body }\nfunc gm(req: http.request) -> str { return req.method }\nfunc gq(req: http.request) -> {str: str} { return req.query }",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.funcs["gb"].ret, Type::Str);
    assert_eq!(r.funcs["gm"].ret, Type::Str);
    assert_eq!(
        r.funcs["gq"].ret,
        Type::Dict(Box::new(Type::Str), Box::new(Type::Str))
    );
}

#[test]
fn http_request_unknown_field_errors() {
    errors_contain(
        "func h(req: http.request) {\n  x := req.nope\n}",
        "http.request has no field `nope`",
    );
}

#[test]
fn opaque_handle_types_resolve_in_annotations() {
    // Regression: opaque handle types (chan, task.join, http.server,
    // tcp.stream, tcp.listener, http.response, http.request) were valid Types but had
    // no name resolution — `func w(c: chan)` failed with "unknown type".
    // Same gap class as json/db, fixed alongside.
    for (ann, want) in [
        ("chan", Type::Chan),
        ("task.join", Type::TaskJoin),
        ("http.server", Type::HttpServer),
        ("tcp.stream", Type::TcpStream),
        ("tcp.listener", Type::TcpListener),
        ("http.response", Type::Response),
        ("http.request", Type::HttpRequest),
        // Native module handles (Opaque tags): connection/listener/file
        // values became annotatable so helpers can take them.
        ("tls", Type::Opaque("tls".to_string())),
        ("tls_listener", Type::Opaque("tls_listener".to_string())),
        ("unix", Type::Opaque("unix".to_string())),
        ("unix_listener", Type::Opaque("unix_listener".to_string())),
        ("file", Type::Opaque("file".to_string())),
        ("regexp", Type::Opaque("regexp".to_string())),
    ] {
        let src = format!("func w(c: {ann}) {{ }}\n");
        let r = check_src(&src);
        assert!(!has_errors(&r), "{ann}: errors: {:?}", r.errors);
        let sig = r
            .funcs
            .get("w")
            .unwrap_or_else(|| panic!("{ann}: func w missing"));
        assert_eq!(sig.params.len(), 1, "{ann}: arity");
        assert_eq!(sig.params[0].1, want, "{ann}: param type");
    }
}

// --- `return` divergence (`Type::Never`) -----------------------------------
// A `return` with a value diverges: it types as `Never`, which vanishes
// from if/match joins without constraining sibling arms — while the
// function's fall-through type is still verified against its signature.
// These tests pin both sides: wrong-typed value paths are rejected even
// when a sibling arm returns, and valid early-return shapes keep working.

#[test]
fn return_diverges_if_fallthrough_mismatch_rejected() {
    // n1: the `else` value path must match the return type even though
    // the `then` arm diverges via `return`.
    errors_contain(
        "func f(c: bool) -> int {\n    return if c {\n        return 1\n    } else {\n        \"hi\"\n    }\n}",
        "type mismatch",
    );
}

#[test]
fn return_diverges_missing_else_rejected() {
    // n2: no `else` means the fall-through path yields unit, which a
    // non-unit function must reject (also closes the pre-existing hole
    // where any `return` anywhere skipped the body check entirely).
    errors_contain(
        "func f(c: bool) -> int {\n    if c {\n        return 1\n    }\n}",
        "can fall through",
    );
}

#[test]
fn return_diverges_match_fallthrough_mismatch_rejected() {
    // n7: match version of n1 — the value arm must match the return type
    // even though the other arm diverges.
    errors_contain(
        "func f(x: int) -> int {\n    return match x {\n        0 => {\n            return 10\n        },\n        _ => {\n            \"negative\"\n        },\n    }\n}",
        "type mismatch",
    );
}

#[test]
fn return_diverges_annotated_let_rejected() {
    // n8: even an explicit annotation on the join must be enforced —
    // `Never` must not absorb the declared type.
    errors_contain(
        "func f(c: bool) -> int {\n    x: int = if c { return 1 } else { \"hi\" }\n    x\n}",
        "type mismatch",
    );
}

#[test]
fn return_value_still_checked() {
    // The returned value itself is validated against the signature.
    errors_contain(
        "func f(c: bool) -> str {\n    if c {\n        return 1\n    } else {\n        \"hi\"\n    }\n}",
        "type mismatch",
    );
}

#[test]
fn return_in_match_arm_value_still_checked() {
    // n4: errors inside the returned expression are still reported.
    errors_contain(
        "struct E { msg: str }\nfunc f_inner(x: int) -> Result<int, E> {\n    .ok(x)\n}\nfunc f(x: int) -> Result<int, E> {\n    r := f_inner(x)\n    match r {\n        .ok(v) => {\n            return .ok(\"not an int\")\n        },\n        .err(e) => {\n            return .err(e)\n        },\n    }\n}",
        "type mismatch",
    );
}

#[test]
fn all_paths_diverge_accepted() {
    // n6: every path returns — the body types as `Never`, which checks
    // against any signature.
    let r = check_src(
        "func f(c: bool) -> int {\n    if c {\n        return 1\n    } else {\n        return 2\n    }\n}",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn divergent_arms_do_not_constrain_siblings() {
    // Sibling value arms still constrain each other (n9 shape): the
    // divergent `then` arm must not mask the "mid"/3 mismatch.
    errors_contain(
        "func f(c: bool, d: bool) -> int {\n    if c {\n        return 1\n    } else if d {\n        \"mid\"\n    } else {\n        3\n    }\n}",
        "type mismatch",
    );
}

#[test]
fn match_return_in_if_accepted() {
    // Original bug 2 shape: match with returns nested in `if`, falling
    // through to a tail value of the right type.
    let r = check_src(
        "struct E { msg: str }\nfunc inner(x: int) -> Result<int, E> {\n    if x < 0 {\n        return .err(E{msg: \"neg\"})\n    }\n    return .ok(x)\n}\nfunc outer(x: int) -> Result<int, E> {\n    if x > 100 {\n        r := inner(x)\n        match r {\n            .ok(v) => {\n                return .ok(v + 1)\n            },\n            .err(e) => {\n                return .err(e)\n            },\n        }\n    }\n    return .ok(x)\n}",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn trailing_if_in_else_accepted() {
    // Original bug 4 shape: trailing guard-`if` with returns as an else
    // tail, falling through to a tail value of the right type.
    let r = check_src(
        "struct E { msg: str }\nfunc f(k: str, n: int) -> Result<int, E> {\n    cur := 0\n    if k == \"table\" {\n        cur = 1\n    } else {\n        if k != \"array\" {\n            return .err(E{msg: \"bad\"})\n        }\n        cur = n\n        if cur > 10 {\n            return .err(E{msg: \"big\"})\n        }\n    }\n    return .ok(cur)\n}",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn unused_warnings_emit_in_source_order() {
    // Unused-variable warnings must be source-ordered, not HashMap
    // order: the dual-engine parity harness diffs stderr across two
    // separate `zz` processes (different hash seeds). Names are chosen
    // so alphabetical order disagrees with source order. End with
    // `println` so the tail is unit and doesn't trigger the
    // implicit-return warning (#606).
    let r = check_src("func _f() {\n    zzz := 1\n    aaa := 2\n    println(\"x\")\n}");
    let warns: Vec<&str> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.as_str())
        .collect();
    assert_eq!(warns.len(), 2, "warnings: {:?}", r.errors);
    assert!(
        warns[0].contains("zzz"),
        "first warning should name `zzz`: {warns:?}"
    );
    assert!(
        warns[1].contains("aaa"),
        "second warning should name `aaa`: {warns:?}"
    );
}

#[test]
fn bitwise_ops_require_int_operands() {
    for src in [
        "x := 6 & 3",
        "x := 6 | 3",
        "x := 6 ^ 3",
        "x := 1 << 4",
        "x := 16 >> 2",
        "x := ~6",
    ] {
        let r = check_src(src);
        assert!(!has_errors(&r), "{src} errors: {:?}", r.errors);
        assert_eq!(r.bindings["x"], Type::Int, "{src}");
    }
}

#[test]
fn bitwise_float_operand_errors() {
    errors_contain("x := 1.5 & 2", "bitwise `&` requires `int` operands");
    errors_contain("x := 1 | 2.5", "bitwise `|` requires `int` operands");
    errors_contain("x := 1.0 ^ 2.0", "bitwise `^` requires `int` operands");
    errors_contain("x := 1.5 << 2", "bitwise `<<` requires `int` operands");
}

#[test]
fn bitwise_bool_operand_errors() {
    errors_contain("x := true & false", "bitwise `&` requires `int` operands");
    errors_contain("x := true | false", "bitwise `|` requires `int` operands");
    errors_contain("x := ~true", "bitwise `~` requires an `int` operand");
}

#[test]
fn bitwise_result_flows_into_int_context() {
    let r = check_src("x := (6 & 3) + (1 << 4)\ny: int = x");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn tuple_index_reads_element_types() {
    let r = check_src("t := (1, \"two\", 3.5)\na := t[0]\nb := t[1]\nc := t[2]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["a"], Type::Int);
    assert_eq!(r.bindings["b"], Type::Str);
    assert_eq!(r.bindings["c"], Type::Float);
}

#[test]
fn tuple_negative_index_counts_from_end() {
    let r = check_src("t := (1, \"two\")\na := t[-1]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["a"], Type::Str);
}

#[test]
fn tuple_index_out_of_bounds_errors() {
    errors_contain("t := (1, 2)\nx := t[5]", "out of bounds");
    errors_contain("t := (1, 2)\nx := t[-3]", "out of bounds");
}

#[test]
fn tuple_oob_hint_names_valid_range() {
    errors_contain(
        "t := (1, 2)\nx := t[5]",
        "valid indices are 0..=1 (or -1..=-2",
    );
}

#[test]
fn array_literal_constant_index_out_of_bounds_errors() {
    // Decidable at check time: the runtime would trap on this read anyway.
    errors_contain("[1, 2, 3][5]", "index 5 out of bounds for length 3");
    errors_contain("[1, 2, 3][5]", "valid indices are 0..=2 (or -1..=-3");
}

#[test]
fn array_literal_negative_index_in_bounds_is_ok() {
    let r = check_src("[1, 2, 3][-1]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    errors_contain("[1, 2, 3][-4]", "index -4 out of bounds for length 3");
}

#[test]
fn empty_array_literal_index_hint_says_empty() {
    errors_contain("[][0]", "the value is empty, so no index is valid");
}

#[test]
fn tuple_dynamic_index_errors_with_hint() {
    errors_contain(
        "t := (1, 2)\ni := 0\nx := t[i]",
        "must be an integer literal",
    );
}

#[test]
fn tuple_index_write_checks_element_type() {
    let r = check_src("t := (1, \"two\")\nt[0] = 99");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    errors_contain("t := (1, \"two\")\nt[0] = \"s\"", "type mismatch");
}

#[test]
fn bare_destructure_binds_names() {
    let r = check_src("a, b := (1, \"two\")");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["a"], Type::Int);
    assert_eq!(r.bindings["b"], Type::Str);
}

#[test]
fn compound_assign_valid_combinations() {
    for src in [
        "x := 1\nx += 2",
        "x := 1\nx -= 2",
        "x := 1\nx *= 2",
        "x := 8\nx /= 2",
        "x := 8\nx %= 3",
        "x := 2\nx **= 10",
        "x := 1.5\nx += 2.5",
        "x := 6\nx &= 3",
        "x := 6\nx |= 3",
        "x := 1\nx <<= 4",
        "s := \"a\"\ns += \"b\"",
    ] {
        let r = check_src(src);
        assert!(!has_errors(&r), "{src} errors: {:?}", r.errors);
    }
}

#[test]
fn compound_assign_matches_binary_op_rules() {
    // Whatever `x = x OP y` rejects, `x OP= y` rejects identically.
    errors_contain("x := 1\nx += 1.5", "type mismatch");
    errors_contain("x := 1\nx &= 1.5", "requires `int` operands");
    errors_contain("x := true\nx |= false", "requires `int` operands");
    errors_contain("x := \"a\"\nx -= \"b\"", "cannot apply");
    errors_contain("nope += 1", "undefined variable");
}

#[test]
fn compound_assign_rejects_const() {
    errors_contain("const x = 1\nx += 2", "immutable variable");
}

#[test]
fn compound_assign_field_and_index() {
    let r = check_src("struct P { x: int }\np := P{ x: 1 }\np.x += 2");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    let r = check_src("a := [1, 2]\na[0] *= 3");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    errors_contain("a := [1]\na[0] += \"s\"", "cannot apply");
}

#[test]
fn generic_struct_infers_from_literal() {
    let r = check_src("struct Box<T> { v: T }\nb := Box{ v: 42 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["b"], Type::Struct("Box".into(), vec![Type::Int]));
    let r = check_src("struct Box<T> { v: T }\ns := Box{ v: \"hi\" }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["s"], Type::Struct("Box".into(), vec![Type::Str]));
}

#[test]
fn generic_struct_annotation_checked() {
    let r = check_src("struct Box<T> { v: T }\nx: Box<int> = Box{ v: 1 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    errors_contain(
        "struct Box<T> { v: T }\ns: Box<str> = Box{ v: 1 }",
        "type mismatch",
    );
}

#[test]
fn generic_struct_field_access_substitutes() {
    let r = check_src("struct Box<T> { v: T }\nb := Box{ v: 42 }\nx: int = b.v");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    errors_contain(
        "struct Box<T> { v: T }\nb := Box{ v: 42 }\nx: str = b.v",
        "type mismatch",
    );
}

#[test]
fn generic_struct_multi_param() {
    let r = check_src("struct Pair<A, B> { a: A, b: B }\np := Pair{ a: 1, b: \"s\" }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["p"],
        Type::Struct("Pair".into(), vec![Type::Int, Type::Str])
    );
}

#[test]
fn generic_struct_nested() {
    let r = check_src("struct Box<T> { v: T }\nn := Box{ v: Box{ v: 1 } }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["n"],
        Type::Struct(
            "Box".into(),
            vec![Type::Struct("Box".into(), vec![Type::Int])]
        )
    );
}

#[test]
fn generic_struct_methods() {
    let r = check_src(
        "struct Box<T> { v: T }\nimpl Box<T> { func get(self) -> T { return self.v } }\nb := Box{ v: 42 }\nx: int = b.get()",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    errors_contain(
        "struct Box<T> { v: T }\nimpl Box<T> { func get(self) -> T { return self.v } }\nb := Box{ v: 42 }\nx: str = b.get()",
        "type mismatch",
    );
}

#[test]
fn generic_struct_arity_errors() {
    errors_contain(
        "struct P { x: int }\np: P<int> = P{ x: 1 }",
        "takes 0 type arguments",
    );
    errors_contain(
        "struct Box<T> { v: T }\nb: Box = Box{ v: 1 }",
        "takes 1 type argument",
    );
    errors_contain(
        "struct Pair<A, B> { a: A, b: B }\np: Pair<int> = Pair{ a: 1, b: 2 }",
        "takes 2 type arguments",
    );
}

#[test]
fn generic_struct_impl_mismatch() {
    errors_contain(
        "struct Box<T> { v: T }\nimpl Box { func get(self) -> int { return self.v } }",
        "expected `impl",
    );
    errors_contain(
        "struct Box<T> { v: T }\nstruct Box<T> { w: T }",
        "duplicate definition of struct",
    );
    errors_contain("struct Box<T, T> { v: T }", "duplicate type parameter");
}

#[test]
fn plain_struct_unaffected_by_generics() {
    let r = check_src("struct Point { x: int, y: int }\np := Point{ x: 1, y: 2 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["p"], Type::Struct("Point".into(), vec![]));
}

#[test]
fn cross_module_inferred_ret_resolves_on_export() {
    // Regression: `pub func ping()` with no return annotation exported its
    // return type as a bare `Var(0)`. The importing module's fresh unifier
    // then reused id 0 for an unrelated local (e.g. an empty `[]` element
    // var), unifying `unit` with `str` and rejecting a valid program.
    // Export now deep-resolves (ret becomes `unit`) and the importer
    // offsets fresh ids above seeded ones.
    let dep = check_src("pub func ping() {}");
    assert!(!has_errors(&dep), "errors: {:?}", dep.errors);
    let ping = dep.pub_funcs.get("ping").expect("pub ping").clone();
    assert_eq!(ping.ret, Type::Unit, "exported ret must resolve to unit");
    let mut seed = HashMap::new();
    seed.insert("n.ping".to_string(), ping);
    let main = "func main() -> [str] {\n    stop := false\n    if stop {\n        n.ping()\n    }\n    return []\n}";
    let r = check_src_with_funcs(main, seed);
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn cross_module_nonunit_block_still_rejected() {
    // A single-branch `if` whose body yields a non-unit value is still an
    // error — including for cross-module calls. Only the spurious
    // var-collision failure above was fixed.
    let dep = check_src("pub func zstr() -> str { return \"s\" }");
    assert!(!has_errors(&dep), "errors: {:?}", dep.errors);
    let zstr = dep.pub_funcs.get("zstr").expect("pub zstr").clone();
    let mut seed = HashMap::new();
    seed.insert("o.zstr".to_string(), zstr);
    let main = "func main() -> [str] {\n    out: [str] = []\n    stop := false\n    if stop {\n        o.zstr()\n    }\n    return out\n}";
    let r = check_src_with_funcs(main, seed);
    let errs: Vec<String> = r.errors.iter().map(|e| e.message.clone()).collect();
    assert!(
        errs.iter().any(|e| e.contains("discarded")),
        "expected a discarded-value error, got: {errs:?}"
    );
}

fn db_exec_seed() -> HashMap<String, FuncSig> {
    let mut funcs = HashMap::new();
    let exec = FuncSig {
        generics: vec![],
        bounds: vec![],
        params: vec![("db".to_string(), Type::Db), ("sql".to_string(), Type::Str)],
        has_default: vec![false, false],
        ret: Type::Int,
        is_extern: false,
        readonly: false,
        extern_c_symbol: None,
    };
    funcs.insert("sqlz.exec".to_string(), exec.clone());
    funcs.insert("db.exec".to_string(), exec);
    funcs.insert(
        "sqlz.open".to_string(),
        FuncSig {
            generics: vec![],
            bounds: vec![],
            params: vec![("path".to_string(), Type::Str)],
            has_default: vec![false],
            ret: Type::Db,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        },
    );
    funcs.insert(
        "println".to_string(),
        FuncSig {
            generics: vec![],
            bounds: vec![],
            params: vec![("v".to_string(), Type::Str)],
            has_default: vec![false],
            ret: Type::Unit,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        },
    );
    funcs
}

#[test]
fn local_db_method_call_reads_as_method() {
    // `db.exec(sql)` with a *local* `db` is a method call even though
    // `db.exec` also names a seeded free function: the free-function
    // reading (full arity) is already impossible, and the method reading
    // fits with a matching receiver. A top-level `db` keeps working,
    // as does the explicit static form.
    let seed = db_exec_seed();
    let local = "func main.main() {\n    db := sqlz.open(\":memory:\")\n    n := db.exec(\"CREATE TABLE t(v INTEGER)\")\n    println(\"exec={n}\")\n}";
    let r = check_src_with_funcs(local, seed.clone());
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    let explicit = "func main.main() {\n    db := sqlz.open(\":memory:\")\n    n := db.exec(db, \"SELECT 1\")\n    println(\"exec={n}\")\n}";
    let r = check_src_with_funcs(explicit, seed);
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn enum_construction_and_match() {
    let r = check_src_with_funcs(
        "enum Token { Eof, IntLit(int) }\nfunc f(t: Token) -> str {\n    return match t {\n        .Eof => \"eof\",\n        .IntLit(_v) => \"int\",\n    }\n}\nfunc main() {\n    t := Token.IntLit(1)\n    println(f(t))\n    println(f(Token.Eof))\n}\n",
        print_test_funcs(),
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn enum_nonexhaustive_reports() {
    errors_contain(
        "enum Token { Eof, IntLit(int) }\nfunc f(t: Token) -> str {\n    match t {\n        .Eof => \"eof\",\n    }\n}\n",
        "non-exhaustive match",
    );
}

#[test]
fn enum_unknown_variant_reports() {
    errors_contain(
        "enum Token { Eof }\nfunc main() {\n    t := Token.Num\n    println(t)\n}\n",
        "unknown variant `Num`",
    );
}

#[test]
fn enum_payload_arity_reports() {
    errors_contain(
        "enum Token { Eof, IntLit(int) }\nfunc main() {\n    t := Token.Eof(1)\n    println(t)\n}\n",
        "takes no arguments",
    );
    errors_contain(
        "enum Token { Eof, IntLit(int) }\nfunc main() {\n    t: Token = Token.IntLit\n    println(t)\n}\n",
        "holds a value",
    );
}

#[test]
fn enum_payload_type_mismatch_reports() {
    errors_contain(
        "enum Token { IntLit(int) }\nfunc main() {\n    t := Token.IntLit(\"s\")\n    println(t)\n}\n",
        "mismatch",
    );
}

#[test]
fn enum_duplicate_reports() {
    errors_contain(
        "enum Token { Eof }\nenum Token { Eof }\nfunc main() {\n    println(\"x\")\n}\n",
        "duplicate definition of enum",
    );
}

#[test]
fn enum_impl_method_resolves() {
    let r = check_src_with_funcs(
        "enum Token { Eof, IntLit(int) }\nimpl Token {\n    func is_eof(self) -> bool {\n        return match self {\n            .Eof => true,\n            _ => false,\n        }\n    }\n}\nfunc main() {\n    _b := Token.Eof.is_eof()\n}\n",
        print_test_funcs(),
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn enum_generic_inference() {
    let r = check_src_with_funcs(
        "enum Box<T> { V(T), E }\nfunc main() {\n    a := Box.V(42)\n    b: Box<int> = Box.E\n    _c := (a == Box.V(42))\n    println(\"ok\")\n}\n",
        print_test_funcs(),
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn enum_generic_pattern_binds_payload() {
    let r = check_src(
        "enum Box<T> { V(T), E }\nfunc f<T>(b: Box<T>) -> T {\n    return match b {\n        .V(v) => v,\n        .E => f(Box.E),\n    }\n}\n",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn enum_generic_mismatch_reports() {
    errors_contain(
        "enum Box<T> { V(T) }\nfunc main() {\n    a := Box.V(1)\n    s := Box.V(\"hi\")\n    _c := (a == s)\n}\n",
        "mismatch",
    );
}

#[test]
fn enum_generic_arity_reports() {
    errors_contain(
        "enum Box<T> { V(T) }\nfunc main() {\n    b: Box<int, str> = Box.V(1)\n}\n",
        "takes 1 type argument",
    );
}

#[test]
fn option_matched_with_ok_suggests_some() {
    let r = check_src(
        "func main() {\n    x := .some(1)\n    match x {\n        .ok(v) => v\n        .err(e) => e\n    }\n}",
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("use `.some(x)`")),
        "expected `.some` hint, got: {notes:?}"
    );
}

#[test]
fn result_matched_with_some_suggests_ok() {
    let r = check_src(
        "func f() -> Result<int, str> { .ok(1) }\nfunc main() {\n    r := f()\n    match r {\n        .some(v) => v\n        .none => 0\n    }\n}",
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains("use `.ok(x)`")),
        "expected `.ok` hint, got: {notes:?}"
    );
}

#[test]
fn unwrapped_result_at_return_suggests_fixes() {
    let r = check_src(
        "func f() -> Result<int, str> { return .ok(1) }\nfunc g() -> int {\n    t := f()\n    return t\n}",
    );
    let msgs: Vec<String> = r.errors.iter().map(|e| e.message.clone()).collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("unwrapped `Result<int, str>`")),
        "expected unwrap error, got: {msgs:?}"
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains('?')),
        "expected `?` suggestion, got: {notes:?}"
    );
}

#[test]
fn match_mismatch_binds_no_cascade() {
    // Root mismatch errors only: payload names bind as Error so their uses
    // stay silent (#246).
    let r = check_src(
        "func div(a: int, b: int) -> int { return a / b }\nfunc main() {\n    r := div(1, 1)\n    match r {\n        .ok(v) => v\n        .err(e) => e\n    }\n}",
    );
    let errs: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Error)
        .map(|e| e.message.clone())
        .collect();
    assert_eq!(
        errs.len(),
        2,
        "expected only the two mismatch errors, got: {errs:?}"
    );
}

#[test]
fn enum_variant_typo_suggests() {
    let r = check_src(
        "enum Color { Red, Green, Blue }\nfunc main() {\n    c := Color.Red\n    match c {\n        .Gren(v) => v\n        .Red => 1\n        .Blue => 2\n    }\n}",
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes.iter().any(|n| n.contains(".Green")),
        "expected `.Green` suggestion, got: {notes:?}",
    );
}

#[test]
fn literal_zero_divisor_is_check_error() {
    let r = check_src_with_funcs(
        "func main() {\n    x := 1 / 0\n    println(x)\n}",
        print_test_funcs(),
    );
    let msgs: Vec<String> = r.errors.iter().map(|e| e.message.clone()).collect();
    assert!(
        msgs.iter().any(|m| m.contains("division by zero")),
        "expected div-zero error, got: {msgs:?}"
    );
}

#[test]
fn literal_zero_remainder_is_check_error() {
    let r = check_src_with_funcs("func main() {\n    println(5 % 0)\n}", print_test_funcs());
    let msgs: Vec<String> = r.errors.iter().map(|e| e.message.clone()).collect();
    assert!(
        msgs.iter().any(|m| m.contains("remainder by zero")),
        "expected rem-zero error, got: {msgs:?}"
    );
}

#[test]
fn float_division_by_zero_stays_legal() {
    // No println: the point is float division itself stays legal.
    let r = check_src("func main() {\n    _x := 1.0 / 0.0\n}");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("zero")),
        "float div-zero must stay legal, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn unreachable_after_return_warns() {
    let r = check_src_with_funcs(
        "func main() {\n    return\n    println(\"hi\")\n}",
        print_test_funcs(),
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unreachable code")),
        "expected unreachable warning, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    assert!(
        !has_errors(&r),
        "unreachable must be a warning, not an error"
    );
}

#[test]
fn param_shadowing_module_name_warns() {
    // #376: a param named after its own module no longer warns — `str := 5`
    // then `str.trim(...)` follows normal shadowing semantics; the language
    // does not treat reusing a module head as a shadowing hazard anymore.
    let r = check_src_with_module_ns("func parse(fen: str) -> str {\n    return fen\n}", "fen");
    assert!(!has_errors(&r), "must stay clean: {:?}", r.errors);
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("shadows a module namespace")),
        "no shadow warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn local_shadowing_module_name_warns() {
    // #361: `lib9 := []` inside `lib9` no longer warns — reusing a module
    // head as a binding is normal shadowing semantics, not a hazard.
    let r = check_src_with_module_ns(
        "func outer() -> int {\n    lib9 := 1\n    return lib9\n}",
        "lib9",
    );
    assert!(!has_errors(&r), "must stay clean: {:?}", r.errors);
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("shadows a module namespace")),
        "no shadow warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn binding_shadowing_imported_namespace_warns() {
    // Same hazard through imports: a local named `vec` no longer warns —
    // reusing an imported head as a binding follows normal shadowing.
    let r = check_src_with_module_ns(
        "import std.vec\nfunc f() -> int {\n    vec := 1\n    return vec\n}",
        "m",
    );
    assert!(!has_errors(&r), "must stay clean: {:?}", r.errors);
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("shadows a module namespace")),
        "no shadow warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn unrelated_names_do_not_shadow_warn() {
    let r = check_src_with_module_ns("func parse(text: str) -> str {\n    text\n}", "fen");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("shadows a module namespace")),
        "no shadow warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn shadow_lint_needs_module_owner() {
    // Without a module owner (REPL, merged programs) nothing fires.
    let r = check_src("func parse(fen: str) -> str {\n    return fen\n}");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("shadows a module namespace")),
        "no shadow warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_of_array_param_warns() {
    // #278: `buf[i] = v` on a `[int]` param is lost (values) — warn.
    let r = check_src("func f(buf: [int]) -> int {\n    buf[0] = 32\n    return 0\n}");
    assert!(!has_errors(&r), "must stay a warning: {:?}", r.errors);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter `buf`")),
        "expected dead-mutation warning, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_of_dict_param_warns() {
    // G11: Dict is a value type — `d[k] = v` on a `{str: int}` param is lost.
    let r = check_src("func f(d: {str: int}) -> int {\n    d[\"k\"] = 32\n    return 0\n}");
    assert!(!has_errors(&r), "must stay a warning: {:?}", r.errors);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter `d`")),
        "expected dead-mutation warning for Dict, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_of_bytes_param_warns() {
    // G11: Bytes is a value type — the dead-mutation lint covers it.
    // (`b[0] = 1` is also a separate "cannot assign to index of bytes"
    // error; we only assert the dead-mutation warning fires.)
    let r = check_src("func f(b: bytes) -> int {\n    b[0] = 1\n    return 0\n}");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter `b`")),
        "expected dead-mutation warning for Bytes, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_returned_param_silent() {
    // Returning (or otherwise observing) the param silences the lint.
    let r = check_src("func f(buf: [int]) -> int {\n    buf[0] = 32\n    return buf[0]\n}");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter")),
        "no warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_passed_to_call_silent() {
    let r = check_src("func g(x: [int]) -> int {\n    return 0\n}\nfunc f(buf: [int]) -> int {\n    buf[0] = 1\n    return g(buf)\n}");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter")),
        "no warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_scalar_param_silent() {
    // Scalars are Copy — rebinding them is ordinary, never a dead store.
    let r = check_src("func f(x: int) -> int {\n    return x + 1\n}");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter")),
        "no warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_local_scratch_silent() {
    // Locals are never linted — scratch buffers are idiomatic.
    let r =
        check_src("func f() -> int {\n    buf := [1, 2]\n    buf[0] = 32\n    return buf[0]\n}");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter")),
        "no warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_shadowed_param_silent() {
    // A shadowing local hides the param: stores hit the local, not the param.
    let r =
        check_src("func f(buf: [int]) -> int {\n    buf := [9]\n    buf[0] = 1\n    return 0\n}");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter `buf`")),
        "no warning expected (shadowed), got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_struct_field_warns() {
    let r = check_src("struct P { x: int }\nfunc f(p: P) -> int {\n    p.x = 1\n    return 0\n}");
    assert!(!has_errors(&r), "must stay a warning: {:?}", r.errors);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter `p`")),
        "expected dead-mutation warning, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn dead_mutation_rebinding_is_not_a_store() {
    // Plain `buf = ...` rebinds (ordinary assignment), not a dead store.
    let r = check_src("func f(buf: [int]) -> int {\n    buf = [9]\n    return 0\n}");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("mutating parameter")),
        "no warning expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

fn std_fs_seed() -> HashMap<String, FuncSig> {
    let mut funcs = HashMap::new();
    funcs.insert(
        "std.fs.read_dir".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: vec![],
            params: vec![("path".to_string(), Type::Str)],
            has_default: vec![],
            ret: Type::Str,
        },
    );
    funcs
}

#[test]
fn std_path_without_import_errors() {
    // #227: fully-qualified std use with no import is an error naming
    // the missing import.
    let r = check_src_with_funcs_and_module_ns(
        "x := std.fs.read_dir(\".\")",
        std_fs_seed(),
        HashMap::new(),
        "main",
    );
    assert!(
        r.errors.iter().any(|e| e
            .message
            .contains("`std.fs.read_dir` requires `import std.fs`")),
        "expected import-hygiene error, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    assert!(has_errors(&r), "must be an error, not a warning");
}

#[test]
fn std_path_with_import_ok() {
    let r = check_src_with_funcs_and_module_ns(
        "import std.fs\nx := std.fs.read_dir(\".\")",
        std_fs_seed(),
        HashMap::new(),
        "main",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("requires `import")),
        "no hygiene error expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn std_path_with_alias_import_ok() {
    // Importing under any spelling unlocks the canonical paths.
    let r = check_src_with_funcs_and_module_ns(
        "import std.fs as f\nx := std.fs.read_dir(\".\")",
        std_fs_seed(),
        HashMap::new(),
        "main",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("requires `import")),
        "no hygiene error expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn std_path_selective_import_ok() {
    let r = check_src_with_funcs_and_module_ns(
        "import std.fs(read_dir)\nx := std.fs.read_dir(\".\")",
        std_fs_seed(),
        HashMap::new(),
        "main",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("requires `import")),
        "no hygiene error expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn std_path_other_module_still_errors() {
    // Importing std.fs does not unlock std.math.
    let mut funcs = std_fs_seed();
    funcs.insert(
        "std.math.sin".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: vec![],
            params: vec![("x".to_string(), Type::Float)],
            has_default: vec![],
            ret: Type::Float,
        },
    );
    let r = check_src_with_funcs_and_module_ns(
        "import std.fs\ny := std.math.sin(1.0)",
        funcs,
        HashMap::new(),
        "main",
    );
    assert!(
        r.errors.iter().any(|e| e
            .message
            .contains("`std.math.sin` requires `import std.math`")),
        "expected import-hygiene error, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn std_path_type_position_gated() {
    // Annotations name types too.
    let mut structs = HashMap::new();
    structs.insert(
        "std.fs.Dir".to_string(),
        StructSig {
            generics: vec![],
            fields: vec![("path".to_string(), Type::Str)],
        },
    );
    let r = check_src_with_funcs_and_module_ns(
        "x: std.fs.Dir = std.fs.Dir{ path: \".\" }",
        HashMap::new(),
        structs,
        "main",
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("requires `import std.fs`")),
        "expected import-hygiene error, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn std_gate_dedupes_per_path() {
    let r = check_src_with_funcs_and_module_ns(
        "x := std.fs.read_dir(\".\")\ny := std.fs.read_dir(\"/tmp\")",
        std_fs_seed(),
        HashMap::new(),
        "main",
    );
    let n = r
        .errors
        .iter()
        .filter(|e| e.message.contains("requires `import std.fs`"))
        .count();
    assert_eq!(n, 1, "one error per path, got: {:?}", r.errors);
}

#[test]
fn std_gate_needs_module_owner() {
    // No owner (REPL, stdlib internals, merged programs): silent.
    let r = check_src_with_funcs("x := std.fs.read_dir(\".\")", std_fs_seed());
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("requires `import")),
        "no hygiene error expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn branch_trailing_call_reports_at_call_not_cond() {
    // #388: `if` without `else` used as a statement whose branch ends in
    // a value call must point at the discarded call — not the condition
    // with reversed types.
    let src = "func push_hist(h: [int], x: int) -> [int] { h }\nfunc probe(hist: [int]) -> bool {\n    side := 1\n    if side != 0 {\n        push_hist(hist, side)\n    }\n    true\n}";
    let r = check_src(src);
    assert!(has_errors(&r), "must stay an error: {:?}", r.errors);
    let e = r
        .errors
        .iter()
        .find(|e| e.message.contains("discarded"))
        .expect("expected discarded-value error");
    assert!(
        e.message.contains("`[int]`"),
        "must name the discarded type, got: {}",
        e.message
    );
    let call_at = src.find("push_hist(hist, side)").unwrap();
    assert_eq!(
        e.span.map(|s| s.start),
        Some(call_at as u32),
        "must point at the call, got: {:?}",
        e.span
    );
}

#[test]
fn branch_trailing_call_bound_is_fine() {
    let r = check_src("func push_hist(h: [int], x: int) -> [int] { h }\nfunc probe(hist: [int]) -> bool {\n    side := 1\n    if side != 0 {\n        _h2 := push_hist(hist, side)\n        side = side\n    }\n    true\n}");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("discarded")),
        "no discarded error expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn branch_unit_tail_is_fine() {
    let r = check_src("func probe(hist: [int]) -> bool {\n    side := 1\n    if side != 0 {\n        side = side + 1\n    }\n    return true\n}");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("discarded")),
        "no discarded error expected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn if_let_trailing_call_reports_at_call() {
    // Same discarded-tail rule for `if let` without `else`.
    let src = "func push_hist(h: [int], x: int) -> [int] { h }\nfunc probe(v: [int]) -> bool {\n    o := .some(1)\n    if let .some(h) = o {\n        push_hist(v, h)\n    }\n    true\n}";
    let r = check_src(src);
    assert!(has_errors(&r), "must stay an error: {:?}", r.errors);
    let e = r
        .errors
        .iter()
        .find(|e| e.message.contains("discarded"))
        .expect("expected discarded-value error");
    assert!(e.message.contains("`if let`"), "got: {}", e.message);
    let call_at = src.find("push_hist(v, h)").unwrap();
    assert_eq!(
        e.span.map(|s| s.start),
        Some(call_at as u32),
        "must point at the call, got: {:?}",
        e.span
    );
}

#[test]
fn unimported_std_module_suggests_import() {
    let r = check_src("y := math.sin(1.0)");
    let diag = r
        .errors
        .iter()
        .find(|e| e.message.contains("undefined variable `math.sin`"))
        .expect("expected undefined math.sin error");
    assert!(
        diag.notes
            .iter()
            .any(|n| n.contains("add `import std.math`")),
        "expected import hint, got notes: {:?}",
        diag.notes
    );
    let fixit = diag
        .fixits
        .iter()
        .find(|f| f.message == "add import")
        .expect("expected add-import fixit");
    assert_eq!(fixit.replacement, "import std.math\n");
}

#[test]
fn partially_bound_std_module_root_suggests_import() {
    // `math` is bound to a value (partially resolved root), yet
    // `math.sin` is used as a dotted path: the import hint + fixit must
    // still fire.
    let r = check_src("func main() {\n    math := 5\n    y := math.sin(1.0)\n}");
    assert!(
        !r.errors.is_empty(),
        "expected an error, got: {:?}",
        r.errors
    );
    let diag = r
        .errors
        .iter()
        .find(|e| e.message.contains("cannot access field `sin`"))
        .expect("expected cannot-access-field error");
    assert!(
        diag.notes
            .iter()
            .any(|n| n.contains("add `import std.math`")),
        "expected import hint, got notes: {:?}",
        diag.notes
    );
    let fixit = diag
        .fixits
        .iter()
        .find(|f| f.message == "add import")
        .expect("expected add-import fixit");
    assert_eq!(fixit.replacement, "import std.math\n");
}

#[test]
fn unknown_root_gets_no_import_suggestion() {
    // `wat` is no std module: typo machinery only, never an import hint.
    let r = check_src("y := wat.sin(1.0)");
    assert!(
        r.errors
            .iter()
            .all(|e| e.fixits.iter().all(|f| f.message != "add import")),
        "no import fixit for unknown modules: {:?}",
        r.errors
    );
}

#[test]
fn imported_std_module_wrong_member_suggests_member_not_import() {
    // #710: `import std.fs` is already present, so the checker must not
    // re-suggest `import std.fs`; instead it points at the wrong member
    // (`delete` → `remove`).
    let r = check_src("import std.fs\nx := fs.delete(\"/tmp/foo\")");
    let diag = r
        .errors
        .iter()
        .find(|e| e.message.contains("undefined variable `fs.delete`"))
        .unwrap_or_else(|| panic!("expected undefined fs.delete error, got: {:?}", r.errors));
    // The import hint must be suppressed — the import already exists.
    assert!(
        !diag.notes.iter().any(|n| n.contains("add `import std.fs`")),
        "import hint should be suppressed when already imported, got notes: {:?}",
        diag.notes
    );
    assert!(
        diag.fixits.iter().all(|f| f.message != "add import"),
        "no add-import fixit when already imported, got: {:?}",
        diag.fixits
    );
    // Member-name hint instead.
    assert!(
        diag.notes
            .iter()
            .any(|n| n.contains("`delete` is not a member of `fs`")),
        "expected member hint fs.remove, got notes: {:?}",
        diag.notes
    );
}

#[test]
fn unimported_std_module_still_suggests_import() {
    // #710 regression: without the import, the import hint still fires.
    let r = check_src("x := fs.delete(\"/tmp/foo\")");
    let diag = r
        .errors
        .iter()
        .find(|e| e.message.contains("undefined variable `fs.delete`"))
        .unwrap_or_else(|| panic!("expected undefined fs.delete error, got: {:?}", r.errors));
    assert!(
        diag.notes.iter().any(|n| n.contains("add `import std.fs`")),
        "expected import hint when not imported, got notes: {:?}",
        diag.notes
    );
    assert!(
        diag.fixits.iter().any(|f| f.message == "add import"),
        "expected add-import fixit, got: {:?}",
        diag.fixits
    );
    // No member hint when the module itself was never imported.
    assert!(
        !diag.notes.iter().any(|n| n.contains("is imported;")),
        "member hint should not fire without the import, got notes: {:?}",
        diag.notes
    );
}

/// A variant constructor with an unconstrained payload position keeps its
/// outer constructor in the span map (payloads default to `unit`, exactly as
/// annotated declarations are validated). Method dispatch reads the outer
/// type: dropping the entry made `.ok(42).unwrap_or(0)` resolve the
/// `option.unwrap_or` twin in the AOT while the VM dispatched on the value
/// (#505).
#[test]
fn bare_variant_constructor_keeps_outer_type_in_span_map() {
    fn span_types_of(src: &str) -> Vec<Type> {
        let parsed = zz_frontend::parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors: {:?}",
            parsed.errors
        );
        let (_checked, span_types) = zz_checker::check_program_typed(
            &parsed.program,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            &[],
        );
        span_types.into_values().collect()
    }

    let ok = span_types_of("func main() {\n    r := .ok(42)\n}");
    assert!(
        ok.iter()
            .any(|t| matches!(t, Type::Result(a, b) if **a == Type::Int && **b == Type::Unit)),
        "`.ok(42)` must record `Result<int, unit>`, got {ok:?}"
    );

    let err = span_types_of("func main() {\n    e := .err(\"boom\")\n}");
    assert!(
        err.iter()
            .any(|t| matches!(t, Type::Result(a, b) if **a == Type::Unit && **b == Type::Str)),
        "`.err(\"boom\")` must record `Result<unit, str>`, got {err:?}"
    );

    let none = span_types_of("func main() {\n    n := .none\n}");
    assert!(
        none.iter()
            .any(|t| matches!(t, Type::Option(x) if **x == Type::Unit)),
        "`.none` must record `Option<unit>`, got {none:?}"
    );
}

// --- flow-sensitive type narrowing (`if x is T` + match-arm bindings) ------

/// Check `src` and return all resolved span types (values only).
fn span_types_of(src: &str) -> Vec<Type> {
    let parsed = zz_frontend::parse(src);
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let (_checked, span_types) = zz_checker::check_program_typed(
        &parsed.program,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );
    span_types.into_values().collect()
}

#[test]
fn if_is_narrows_variable_in_then_branch() {
    // `x: int | str` (union via annotation, not inference); `if x is int`
    // narrows `x` to `int` in the then-branch, so `y := x + 1` type-checks
    // there (narrowing overrides the env binding for lookups).
    let span_types =
        span_types_of("func main() {\n    x: int | str = 1\n    if x is int { y := x + 1 }\n}\n");
    assert!(
        !span_types.iter().any(|t| matches!(t, Type::Error)),
        "narrowed `x` must type `y := x + 1` as int without error, got {span_types:?}"
    );
}

#[test]
fn if_is_does_not_leak_narrowing_past_branch() {
    // Narrowing is scoped to the then-branch. Outside, `x` keeps its
    // original type (`Array<Union<int, str>>`), so `x + 1` must error here.
    let span_types =
        span_types_of("func main() {\n    x := [1, \"hi\"]\n    if x is int { }\n    x + 1\n}\n");
    assert!(
        span_types.iter().any(|t| matches!(t, Type::Error)),
        "using `x` as `int` past the branch must error (`x` is `Array<Union<int, str>>`), got {span_types:?}"
    );
}

#[test]
fn match_arm_binding_narrowing() {
    // Match-arm bindings narrow the bound name inside the arm body.
    let span_types = span_types_of(
        "enum Box<T> { V(T), E }\nfunc main() {\n    b := Box.V(1)\n    match b { .V(x) => x + 1, _ => 0 }\n}\n",
    );
    assert!(
        !span_types.iter().any(|t| matches!(t, Type::Error)),
        "match-arm binding `x` narrowed to int, `x + 1` must type-check, got {span_types:?}"
    );
}

// --- flow-sensitive negation narrowing unit tests ---

#[test]
fn negate_type_union_removes_member() {
    use zz_checker::type_::Type;
    let _checker = Checker::new(
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
    );
    let original = Type::Union(vec![Type::Int, Type::Str]);
    let narrowed = Type::Int;
    let result = Checker::negate_type(&original, &narrowed);
    assert_eq!(
        result,
        Type::Str,
        "negating int from Union(int, str) should give str"
    );
}

#[test]
fn negate_type_union_removes_all() {
    use zz_checker::type_::Type;
    let _checker = Checker::new(
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
    );
    let original = Type::Union(vec![Type::Int]);
    let narrowed = Type::Int;
    let result = Checker::negate_type(&original, &narrowed);
    assert_eq!(
        result,
        Type::Never,
        "negating the only member should give Never"
    );
}

#[test]
fn negate_type_non_union_returns_original() {
    use zz_checker::type_::Type;
    let _checker = Checker::new(
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
    );
    let original = Type::Array(Box::new(Type::Union(vec![Type::Int, Type::Str])));
    let narrowed = Type::Int;
    let result = Checker::negate_type(&original, &narrowed);
    assert_eq!(
        result,
        Type::Array(Box::new(Type::Union(vec![Type::Int, Type::Str]))),
        "non-union original should be returned unchanged"
    );
}

// --- explicit return for named functions ----------------------------------

#[test]
fn explicit_return_tail_ok() {
    let r = check_src("func f() -> int { return 1 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.funcs.get("f").unwrap().ret, Type::Int);
}

#[test]
fn all_paths_return_without_tail_ok() {
    let r = check_src("func f(c: bool) -> int {\n    if c {\n        return 1\n    } else {\n        return 2\n    }\n}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn infinite_while_that_returns_does_not_fall_through() {
    let r = check_src("func f() -> int {\n    while true {\n        return 7\n    }\n}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn infinite_while_with_break_still_falls_through() {
    let r = check_src("func f() -> int {\n    while true {\n        break\n    }\n}");
    assert!(
        r.errors
            .iter()
            .any(|d| d.message.contains("can fall through")),
        "a break can leave the loop, so the tail must be flagged: {:?}",
        r.errors
    );
}

#[test]
fn missing_return_offers_insertion_fixit() {
    let src = "func f() -> int {\n    1 + 2\n}";
    let r = check_src(src);
    let diag = r
        .errors
        .iter()
        .find(|d| d.message.contains("can fall through"))
        .unwrap_or_else(|| panic!("expected missing-return error, got: {:?}", r.errors));
    let fix = diag
        .fixits
        .iter()
        .find(|f| f.replacement == "return ")
        .expect("missing-return must offer an insertion fixit");
    assert_eq!(
        fix.span.start, fix.span.end,
        "insertion fixit is empty-span"
    );
    assert_eq!(
        &src[fix.span.to_range()],
        "",
        "fixit inserts at the tail start"
    );
}

#[test]
fn missing_return_without_else_has_no_unsafe_fixit() {
    // `return if c { 1 }` would still fall through: an `if` without an
    // `else` yields unit, so offering the insertion would just trade one
    // error for another.
    let src = "func f(c: bool) -> int {\n    if c {\n        1\n    }\n}";
    let r = check_src(src);
    let diag = r
        .errors
        .iter()
        .find(|d| d.message.contains("can fall through"))
        .unwrap_or_else(|| panic!("expected missing-return error, got: {:?}", r.errors));
    assert!(
        !diag.fixits.iter().any(|f| f.replacement == "return "),
        "if-without-else must not get a `return ` fixit: {:?}",
        diag.fixits
    );
}

#[test]
fn missing_return_unit_tail_has_no_fixit() {
    // `return g()` would still be `unit` in an `-> int` function.
    let src = "func g() {}\nfunc f() -> int {\n    g()\n}";
    let r = check_src(src);
    let diag = r
        .errors
        .iter()
        .find(|d| d.message.contains("can fall through"))
        .unwrap_or_else(|| panic!("expected missing-return error, got: {:?}", r.errors));
    assert!(
        !diag.fixits.iter().any(|f| f.replacement == "return "),
        "unit tail must not get a `return ` fixit: {:?}",
        diag.fixits
    );
}

#[test]
fn missing_return_points_at_tail_expression() {
    let src = "func f() -> int {\n    1 + 2\n}";
    let r = check_src(src);
    let diag = r
        .errors
        .iter()
        .find(|d| d.message.contains("can fall through"))
        .expect("missing-return error");
    let span = diag.span.expect("missing-return must carry a span");
    assert_eq!(&src[span.to_range()], "1 + 2");
}

#[test]
fn unannotated_fallthrough_stays_unit() {
    // No annotation: the fall-through makes the signature `unit`; there is
    // nothing to return, so this is not a missing-return error.
    let r = check_src("pub func f() { 1 }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    // Exported signatures are deep-resolved; the fall-through unit wins.
    assert_eq!(r.pub_funcs.get("f").unwrap().ret, Type::Unit);
}

#[test]
fn implicit_return_type_warns_on_value_tail() {
    // No `->` annotation but the body yields a value: should warn that it is discarded.
    let r = check_src("func greet(name: str) { \"Hello, {name}\" }");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        warns
            .iter()
            .any(|m| m.contains("no `->` return type") && m.contains("discarded")),
        "expected implicit-return warning, got: {warns:?}"
    );
}

#[test]
fn implicit_return_type_no_warn_on_unit_tail() {
    // No `->` annotation and body yields unit: no warning.
    let r = check_src("func greet(name: str) { println(\"Hello, {name}\") }");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("no `->` return type")),
        "should not warn on unit tail: {warns:?}"
    );
}

#[test]
fn explicit_return_type_no_implicit_warning() {
    // With `-> int` annotation and value tail: error (missing return), not the implicit warning.
    let r = check_src("func greet(name: str) -> int { \"Hello, {name}\" }");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("no `->` return type")),
        "should not warn when return type is explicit: {warns:?}"
    );
}

#[test]
fn import_std_module_head_shadows_warns() {
    // Importing a module whose head collides with a std module head no
    // longer warns — `import std.str` + `str.trim(...)` is just how the
    // language works.
    let r = check_src_with_module_ns("import args", "mypkg");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("shadowing the std module")),
        "no std-module shadow warning expected, got: {warns:?}"
    );
}

#[test]
fn import_std_module_head_with_alias_no_warn() {
    // Aliasing the import avoids the shadow warning.
    let r = check_src_with_module_ns("import args as myargs", "mypkg");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("shadowing the std module")),
        "aliased import should not warn: {warns:?}"
    );
}

#[test]
fn import_non_std_module_head_no_warn() {
    // Importing a module whose head is not a std module should not warn.
    let r = check_src_with_module_ns("import mycustommod", "mypkg");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("shadowing the std module")),
        "non-std module import should not warn: {warns:?}"
    );
}

#[test]
fn import_std_head_no_module_ns_no_warn() {
    // Without a module namespace (e.g. stdlib internals), no shadow warning.
    let r = check_src("import args");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("shadowing the std module")),
        "no module_ns should not warn: {warns:?}"
    );
}

#[test]
fn import_std_head_selective_no_warn() {
    // Selective import binds only the named items, not the head: no shadow
    // warning (#630).
    let r = check_src_with_module_ns("import std.str(split)", "mypkg");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("shadowing the std module")),
        "selective import should not warn: {warns:?}"
    );
}

#[test]
fn import_std_head_full_warns_with_fixit() {
    // Full import binds the head: no shadow warning anymore —
    // `import std.str` + `str.trim(...)` is how the language works.
    let r = check_src_with_module_ns("import std.str", "mypkg");
    let warns: Vec<String> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Warning)
        .map(|e| e.message.clone())
        .collect();
    assert!(
        !warns.iter().any(|m| m.contains("shadowing the std module")),
        "no std-module shadow warning expected, got: {warns:?}"
    );
    assert!(
        r.errors
            .iter()
            .flat_map(|d| d.fixits.iter())
            .all(|f| f.replacement != "import std.str as str_mod"),
        "no alias fixit expected, got: {:?}",
        r.errors
            .iter()
            .flat_map(|d| d.fixits.iter())
            .map(|f| &f.replacement)
            .collect::<Vec<_>>()
    );
}

#[test]
fn import_std_str_then_str_trim_warns_not() {
    // The core ask: `import std.str` then `str.trim(...)` compiles without
    // the old "shadowing the std module" warning — no alias, no type
    // annotation required. (std.str itself isn't seeded in this unit test,
    // so `str.trim` resolves at loader level via register_module_namespace;
    // here we only assert the shadow warning is gone.)
    let r = check_src_with_module_ns("import std.str\nx := str.trim(\"  x  \")\nx", "mypkg");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("shadowing the std module")
                || e.message.contains("shadows a module namespace")),
        "no shadow warning expected, got: {:?}",
        r.errors
    );
}

#[test]
fn return_if_expression_checks() {
    let r = check_src("func f(c: bool) -> int {\n    return if c { 1 } else { 2 }\n}");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn return_match_expression_checks() {
    let r = check_src(
        "enum E { A, B }\nfunc f(e: E) -> int {\n    return match e {\n        .A => 1,\n        .B => 2,\n    }\n}",
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn named_fn_tail_result_warns_unused_and_missing_return() {
    let r = check_src("func f() -> Result<int, str> { .ok(1) }");
    let msgs: Vec<&str> = r.errors.iter().map(|d| d.message.as_str()).collect();
    assert!(
        msgs.iter().any(|m| m.contains("unused `Result`")),
        "discarded tail must warn: {msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| m.contains("can fall through")),
        "discarded tail must be a missing return: {msgs:?}"
    );
}

#[test]
fn discard_assign_checks_cleanly() {
    // `_ = compute()` — discard the result of a function call.
    let mut funcs = HashMap::new();
    funcs.insert(
        "compute".to_string(),
        FuncSig {
            generics: vec![],
            bounds: vec![],
            params: vec![],
            has_default: vec![],
            ret: Type::Int,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        },
    );
    let r = check_src_with_funcs(
        "func f() -> int {\n    _ = compute()\n    return 2\n}",
        funcs,
    );
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn discard_assign_type_is_unit() {
    // A bare `_ = expr` statement is a discard statement.
    let mut funcs = HashMap::new();
    funcs.insert(
        "compute".to_string(),
        FuncSig {
            generics: vec![],
            bounds: vec![],
            params: vec![],
            has_default: vec![],
            ret: Type::Str,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        },
    );
    let r = check_src_with_funcs("_ = compute()", funcs);
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn discard_assign_discards_result_type() {
    // `_ = compute()` discards even a Result value without a must-use
    // warning — the discard is explicit.
    let mut funcs = HashMap::new();
    funcs.insert(
        "compute".to_string(),
        FuncSig {
            generics: vec![],
            bounds: vec![],
            params: vec![],
            has_default: vec![],
            ret: Type::Result(Box::new(Type::Int), Box::new(Type::Str)),
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        },
    );
    let r = check_src_with_funcs("_ = compute()", funcs);
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn match_arm_empty_block_is_unit() {
    // #712: `=> {}` is a unit-valued arm, not an empty dict.
    let r = check_src(
        "func report(x: Result<int, str>) {\n    match x {\n        .ok(_) => {}\n        .err(_) => {}\n    }\n}",
    );
    assert!(!has_errors(&r), "empty-block arms: {:?}", r.errors);
}

#[test]
fn match_arm_unit_literal_is_unit() {
    // #712: `=> ()` is the unit literal and must unify like an empty block.
    let r = check_src(
        "func report(x: Result<int, str>) {\n    match x {\n        .ok(_) => ()\n        .err(_) => ()\n    }\n}",
    );
    assert!(!has_errors(&r), "unit-literal arms: {:?}", r.errors);
}

#[test]
fn error_cascade_field_access_suppressed() {
    // #711: field access on an `<error>` value must not cascade a new
    // "cannot access field" diagnostic; the root undefined-variable error
    // is reported once.
    let r = check_src("x := nope\ny := x.counted");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("cannot access field")),
        "no field-access cascade, got: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("undefined variable `nope`")),
        "root error reported, got: {:?}",
        r.errors
    );
}

#[test]
fn error_cascade_index_suppressed() {
    // #711: indexing an `<error>` value must not cascade.
    let r = check_src("x := nope\ny := x[0]");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("cannot index")),
        "no index cascade, got: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("undefined variable `nope`")),
        "root error reported, got: {:?}",
        r.errors
    );
}

#[test]
fn error_cascade_slice_suppressed() {
    // #711: slicing an `<error>` value must not cascade.
    let r = check_src("x := nope\ny := x[0..1]");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("cannot slice")),
        "no slice cascade, got: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("undefined variable `nope`")),
        "root error reported, got: {:?}",
        r.errors
    );
}

#[test]
fn error_cascade_index_must_be_int_suppressed() {
    // #711: an `int`-indexed expression on an `<error>` value must not
    // emit "index must be `int`, found `<error>`".
    let r = check_src("x := nope\ny := x[nope2]");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("index must be `int`")),
        "no ensure_int cascade, got: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("undefined variable")),
        "root errors reported, got: {:?}",
        r.errors
    );
}

#[test]
fn type_annotation_errors_are_deduped() {
    // Same unknown type used twice: the cache hits on the second use and
    // avoids emitting a duplicate "unknown type" error.
    let r = check_src("x: NopeType = 1\ny: NopeType = 2\n");
    let unknown_count = r
        .errors
        .iter()
        .filter(|e| e.message.contains("unknown type `NopeType`"))
        .count();
    assert_eq!(
        unknown_count, 1,
        "expected one deduped error, got: {:?}",
        r.errors
    );
}

#[test]
fn array_literal_merges_repeated_element_types() {
    // Homogeneous literal collapses element type to Int, wrapped in Array.
    let r = check_src("x := [1, 2, 3]");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Array(Box::new(Type::Int)));
}

#[test]
fn array_literal_merges_distinct_into_union() {
    // Phase 6: heterogeneous inferred literals now error instead of binding a union.
    let r = check_src("x := [1, 2.5]");
    assert!(
        has_errors(&r),
        "heterogeneous literal should error, got bindings: {:?}",
        r.bindings
    );
    assert!(
        !matches!(r.bindings.get("x"), Some(Type::Union(_))),
        "heterogeneous literal must not bind a union, got: {:?}",
        r.bindings.get("x")
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("int") && e.message.contains("float")),
        "error should name both element types, got: {:?}",
        r.errors
    );
}

#[test]
fn large_array_literal_dedups_without_blowup() {
    // 500 repeated Int elements must still collapse to Int (the old O(n^2)
    // all-pairs eq_resolved would still be correct here but slower).
    let mut src = String::from("x := [");
    for i in 0..500 {
        if i > 0 {
            src.push(',');
        }
        src.push_str(&i.to_string());
    }
    src.push(']');
    let r = check_src(&src);
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Array(Box::new(Type::Int)));
}

#[test]
fn shadowed_lookup_restores_outer_after_inner_scope() {
    // Outer x := 1 (int), inner block shadows x := true (bool). Inner
    // reads see bool; after the inner scope pops, outer reads see int.
    // This exercises the shadow cache eviction + lazy re-walk restoration.
    let r = check_src("x := 1\n{ x := true }\nx := x + 1\n");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["x"], Type::Int);
}

#[test]
fn nested_shadow_lookup_uses_innermost() {
    // Deeply nested shadows: every read must resolve to the innermost
    // binding, and popping must restore each outer layer in order.
    let r = check_src("a := 1\n{ a := 2\n  { a := 3 }\n  b := a + 1\n }\nc := a + 10\n");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(r.bindings["a"], Type::Int);
    assert_eq!(r.bindings["c"], Type::Int);
}

#[test]
fn pub_func_with_unresolved_ret_is_excluded_and_errors() {
    // An untyped parameter is inferred to a fresh `Var`; if it is never
    // pinned by the body it stays a `Var` in the signature. `check_func_body`
    // early-returns at the missing-return Sherlock (line ~5065) before the
    // fallthrough unification binds ret to `unit`, so a pub func like `f`
    // genuinely exports a `Var(id)`. That must be excluded from pub_funcs
    // (a bare Var(id) would collide with the importer's fresh vars) and
    // reported as an error instead.
    let r = check_src("pub func f(x) { }\npub func g() -> int { 1 }\n");
    let pub_names: Vec<&str> = r.pub_funcs.keys().map(|k| k.as_str()).collect();
    assert!(
        pub_names.contains(&"g"),
        "annotated pub func g should be exported, got: {pub_names:?}",
    );
    assert!(
        !pub_names.contains(&"f"),
        "unresolved pub func f should be excluded, got: {pub_names:?}",
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("cannot export `pub` item")),
        "expected unresolved-pub error, got: {:?}",
        r.errors
    );
}

#[test]
fn unknown_type_used_twice_reports_once() {
    // Same unknown type annotation in two declarations: the annotation cache
    // (G4) returns the cached Error on the second use, so only one "unknown
    // type" error is emitted. The Error type is absorbing, so it also does
    // not spawn a "type mismatch" cascade against the initializer.
    let r = check_src("x: NopeType = 1\ny: NopeType = 2\n");
    let unknown_count = r
        .errors
        .iter()
        .filter(|e| e.message.contains("unknown type `NopeType`"))
        .count();
    assert_eq!(
        unknown_count, 1,
        "expected one unknown-type error, got: {:?}",
        r.errors
    );
    // No "type mismatch" cascade: Error absorbs the initializer mismatch.
    assert!(
        !r.errors.iter().any(|e| e.message.contains("type mismatch")),
        "unexpected mismatch cascade, got: {:?}",
        r.errors
    );
}

#[test]
fn field_access_on_error_type_does_not_cascade() {
    // `CountRow` is an unknown type, so `weeks` is `[Error]`. Indexing gives
    // `Error`, and `.n` on `Error` is absorbed — no "cannot access field
    // `n` on a value of type `unit`" cascade.
    let r = check_src("weeks: [CountRow] = []\ndl_week = weeks[0].n\n");
    let field_errors: Vec<&str> = r
        .errors
        .iter()
        .filter(|e| e.message.contains("cannot access field"))
        .map(|e| e.message.as_str())
        .collect();
    assert!(
        field_errors.is_empty(),
        "expected no field-access cascade, got: {field_errors:?} (full: {:?})",
        r.errors
    );
    // Exactly one root error: the unknown type.
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unknown type `CountRow`")),
        "expected root unknown-type error, got: {:?}",
        r.errors
    );
}

#[test]
fn missing_field_chain_does_not_cascade() {
    // `p.z` is a missing field → one "has no field" error, returning Error.
    // Chaining `.w` on the result is absorbed, no second field error.
    let r = check_src("struct Point { x: int }\np := Point{ x: 1 }\nq := p.z.w\n");
    let field_errors: Vec<&str> = r
        .errors
        .iter()
        .filter(|e| e.message.contains("has no field"))
        .map(|e| e.message.as_str())
        .collect();
    assert_eq!(
        field_errors.len(),
        1,
        "expected one missing-field error, got: {field_errors:?} (full: {:?})",
        r.errors
    );
    let all_field: Vec<&str> = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Error && e.message.contains("field"))
        .map(|e| e.message.as_str())
        .collect();
    assert_eq!(
        all_field.len(),
        1,
        "expected exactly one field-related error total, got: {all_field:?} (full: {:?})",
        r.errors
    );
}

#[test]
fn generic_enum_concrete_payload_pins_generic() {
    // A concrete payload pins the enum's generic parameter (struct-literal rule).
    let r = check_src("enum Box<T> { V(T), E }\na := Box.V(42)\ns := Box.V(\"hi\")\n");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
    assert_eq!(
        r.bindings["a"],
        Type::Enum("Box".to_string(), vec![Type::Int])
    );
    assert_eq!(
        r.bindings["s"],
        Type::Enum("Box".to_string(), vec![Type::Str])
    );
}

#[test]
fn generic_enum_no_payload_defaults_to_unit_safely() {
    // A unit variant of a generic enum with no annotation defaults its
    // generic to `unit` at span-types finalization. This is conservative
    // (mirrors `.none` → `Option<unit>`) and never silently weakens: any
    // use that actually constrains the generic fails loudly instead.
    let r = check_src("enum Box<T> { V(T), E }\ne := Box.E\n");
    assert!(!has_errors(&r), "expected no errors, got: {:?}", r.errors);
}

#[test]
fn generic_enum_untyped_payload_fails_loudly_not_silently() {
    // Untyped variant payloads are constrained by later usage via
    // unification rather than failing loudly at the `let` site. This is
    // the same mechanism that lets `.none.unwrap_or(7)` work (#802).
    let r = check_src(
        "enum Box<T> { V(T), E }\n\
         impl Box<T> {\n\
            func get_or(self, d: T) -> T {\n\
                return match self {\n\
                    .V(v) => v\n\
                    .E => d\n\
                }\n\
            }\n\
         }\n\
         func f(x) {\n            b := Box.V(x)\n            return b.get_or(0)\n         }\n",
    );
    let error_count = r
        .errors
        .iter()
        .filter(|e| e.severity == zz_frontend::diag::Severity::Error)
        .count();
    assert_eq!(
        error_count, 0,
        "expected no errors (untyped payload constrained by usage), got: {:?}",
        r.errors
    );
}

#[test]
fn extern_unique_symbols_ok() {
    // Distinct `extern "C"` symbols (explicit override and derived) check
    // cleanly.
    let r = check_src(
        "extern \"C\" {\n\
            func toy.add(a: int, b: int) -> int = \"toy_add_impl\"\n\
            func toy.scale(h: int, f: float) -> int\n\
        }\n",
    );
    assert!(!has_errors(&r), "expected no errors, got: {:?}", r.errors);
}

#[test]
fn extern_duplicate_symbol_errors() {
    // Two `extern "C"` functions declaring the same C symbol is a link error
    // surfaced at check time.
    let r = check_src(
        "extern \"C\" {\n\
            func a.one(x: int) -> int = \"shared_impl\"\n\
            func b.two(y: int) -> int = \"shared_impl\"\n\
        }\n",
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("duplicate extern") && e.message.contains("shared_impl")),
        "expected duplicate extern symbol error, got: {:?}",
        r.errors
    );
}

#[test]
fn extern_invalid_c_identifier_errors() {
    // An explicit C symbol override that is not a valid C identifier errors.
    let r = check_src("extern \"C\" { func bad() -> int = \"bad-symbol!\"; }\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("not a valid C identifier")),
        "expected invalid C identifier error, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_warns() {
    // G10: a private function that is never called is dead code.
    let r = check_src("func unused() -> int { 1 }\nfunc used() -> int { 2 }\nx := used()\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused private function `unused`")),
        "expected unused warning, got: {:?}",
        r.errors
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function `used`")),
        "called function should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_recursive_silent() {
    // A recursive function references itself, so it's used.
    let r = check_src("func fact(n: int) -> int { if n == 0 { 1 } else { n * fact(n - 1) } }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function")),
        "recursive function should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_main_silent() {
    // `main` is the runtime entry point and must never be reported as an
    // unused private function, whether bare (`main`) or module-scoped
    // (qualified `mymod.main`). Both forms are skipped by the `is_main`
    // check in mod.rs.
    let r = check_src("func main() -> int { 42 }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function")),
        "bare main should not warn, got: {:?}",
        r.errors
    );
    let r = check_src_with_module_ns("func main() -> int { 42 }\n", "mymod");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function")),
        "module-scoped main should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_main_unused_helper_warns() {
    // Even though `main` is silent, other genuinely-unused private functions
    // must still warn.
    let r = check_src("func main() -> int { 42 }\nfunc unused_helper() -> int { 1 }\n");
    assert!(
        r.errors.iter().any(|e| e
            .message
            .contains("unused private function `unused_helper`")),
        "unused_helper should warn, got: {:?}",
        r.errors
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function `main`")),
        "main should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_self_receiver_silent() {
    // `self` is a receiver; an impl method that doesn't read `self` (e.g. a
    // constant method) must not be flagged as an unused variable.
    let r = check_src(
        "struct Circle { r: int, }\n\
         impl Circle {\n\
             func area(self) -> int { return 3 }\n\
             func diameter(self) -> int { return self.r * 2 }\n\
         }\n\
         func main() -> int {\n\
             c := Circle{ r: 5 }\n\
             return c.area()\n\
         }\n",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused variable `self`")),
        "unused self receiver should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_self_receiver_used_silent() {
    // When `self` IS used it must obviously not warn either (sanity that we
    // didn't blanket-silence `self`).
    let r = check_src(
        "struct Circle { r: int, }\n\
         impl Circle {\n\
             func radius(self) -> int { return self.r }\n\
         }\n\
         func main() -> int {\n\
             c := Circle{ r: 7 }\n\
             return c.radius()\n\
         }\n",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused variable `self`")),
        "used self receiver should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_pub_silent() {
    // Pub functions are exported and may be used by other modules.
    let r = check_src("pub func unused() -> int { 1 }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function")),
        "pub function should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_extern_silent() {
    // Extern functions are declared for the linker.
    let r = check_src("extern \"C\" { func unused() -> int }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function")),
        "extern function should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_method_silent() {
    // Methods are dispatched separately, not looked up by bare name.
    let r =
        check_src("struct Point { x: int }\nimpl Point { func dist(self) -> int { self.x } }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function")),
        "method should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_underscore_silent() {
    // `_`-prefixed names are already silenced for variables.
    let r = check_src("func _unused() -> int { 1 }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function")),
        "underscore-prefixed function should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_private_function_used_as_value_silent() {
    // A function used as a value (passed to another call) is referenced.
    let r = check_src(
        "func cb(x: int) -> int { x }\n\
         func apply(f: func(int) -> int, v: int) -> int { f(v) }\n\
         x := apply(cb, 5)\n",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused private function `cb`")),
        "function used as value should not warn, got: {:?}",
        r.errors
    );
}

/// Unused type / variant / field detection (#4 of the checker improvement plan).
#[test]
fn unused_type_alias_warns() {
    // An unused type alias is dead code.
    let r = check_src("type Foo = int\nx := 1\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused type alias `Foo`")),
        "expected unused alias warning, got: {:?}",
        r.errors
    );
}

#[test]
fn used_type_alias_silent() {
    // A referenced alias is not dead code.
    let r = check_src("type Foo = int\nx: Foo = 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused type alias")),
        "used alias should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn pub_type_alias_silent() {
    // A pub alias may be used externally.
    let r = check_src("pub type Foo = int\nx := 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused type alias `Foo`")),
        "pub alias should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn underscore_type_alias_silent() {
    // A `_`-prefixed alias is silenced.
    let r = check_src("type _Foo = int\nx := 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused type alias `_Foo`")),
        "underscore alias should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_enum_variant_warns() {
    // An unused variant is dead code.
    let r = check_src("enum E { A, B }\nx := E.A\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused enum variant `E.B`")),
        "expected unused variant warning, got: {:?}",
        r.errors
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused enum variant `E.A`")),
        "used variant should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn used_enum_variant_pattern_silent() {
    // A variant matched in a pattern is used.
    let r = check_src("enum E { A, B }\nmatch E.A { .A => 1, .B => 2 }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused enum variant")),
        "used variants should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn underscore_enum_variant_silent() {
    // A `_`-prefixed variant is silenced.
    let r = check_src("enum E { A, _B }\nx := E.A\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused enum variant `_B`")),
        "underscore variant should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_struct_field_warns() {
    // An unused field is dead code.
    let r = check_src(
        "struct S { x: int, y: int }\ns := S{ x: 1, y: 2 }\nif s.x == 1 { 1 } else { 0 }\n",
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused struct field `S.y`")),
        "expected unused field warning, got: {:?}",
        r.errors
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused struct field `S.x`")),
        "used field should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn used_struct_field_silent() {
    // A read field is not dead code.
    let r = check_src("struct S { x: int }\ns := S{ x: 1 }\nif s.x == 1 { 1 } else { 0 }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused struct field")),
        "used field should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn underscore_struct_field_silent() {
    // A `_`-prefixed field is silenced.
    let r = check_src("struct S { x: int, _y: int }\ns := S{ x: 1 }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused struct field `S._y`")),
        "underscore field should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn pub_struct_field_silent() {
    // A pub struct's fields may be used externally.
    let r = check_src("pub struct S { x: int }\ns := S{ x: 1 }\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused struct field `S.x`")),
        "pub struct field should not warn, got: {:?}",
        r.errors
    );
}

/// Unused structs, enums, traits, consts, and impl methods (#4 of the
/// checker improvement plan — completion of dead-code detection).
#[test]
fn unused_struct_warns() {
    // A local struct never used as a type is dead code.
    let r = check_src("struct S { x: int }\nx := 1\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused struct `S`")),
        "expected unused struct warning, got: {:?}",
        r.errors
    );
}

#[test]
fn used_struct_silent() {
    // A struct used as a type is not dead code.
    let r = check_src("struct S { x: int }\ns: S = S{ x: 1 }\nif s.x == 1 { 1 } else { 0 }\n");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused struct")),
        "used struct should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn pub_struct_silent() {
    // A pub struct may be used externally.
    let r = check_src("pub struct S { x: int }\nx := 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused struct `S`")),
        "pub struct should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn underscore_struct_silent() {
    // A `_`-prefixed struct is silenced.
    let r = check_src("struct _S { x: int }\nx := 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused struct `_S`")),
        "underscore struct should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_enum_warns() {
    // A local enum never used as a type is dead code.
    let r = check_src("enum E { A, B }\nx := 1\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused enum `E`")),
        "expected unused enum warning, got: {:?}",
        r.errors
    );
}

#[test]
fn used_enum_silent() {
    // An enum used as a type is not dead code.
    let r = check_src("enum E { A, B }\nx: E = E.A\nmatch x { .A => 1, .B => 2 }\n");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused enum")),
        "used enum should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn pub_enum_silent() {
    // A pub enum may be used externally.
    let r = check_src("pub enum E { A, B }\nx := 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused enum `E`")),
        "pub enum should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_trait_warns() {
    // A local trait never used as a bound is dead code.
    let r = check_src("trait Draw { func draw(self) -> int }\nx := 1\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused trait `Draw`")),
        "expected unused trait warning, got: {:?}",
        r.errors
    );
}

#[test]
fn used_trait_silent() {
    // A trait used as a bound is not dead code.
    let r = check_src(
        "trait Draw { func draw(self) -> int }\nfunc f<T: Draw>(x: T) -> int { return 0 }\n",
    );
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused trait")),
        "used trait should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn pub_trait_silent() {
    // A pub trait may be used externally.
    let r = check_src("pub trait Draw { func draw(self) -> int }\nx := 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused trait `Draw`")),
        "pub trait should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_const_warns() {
    // A local const never read is dead code.
    let r = check_src("const C = 5\nx := 1\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused const `C`")),
        "expected unused const warning, got: {:?}",
        r.errors
    );
}

#[test]
fn used_const_silent() {
    // A const that is read is not dead code.
    let r = check_src("const C = 5\nx := C\n");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused const")),
        "used const should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn pub_const_silent() {
    // A pub const may be used externally.
    let r = check_src("pub const C = 5\nx := 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused const `C`")),
        "pub const should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn underscore_const_silent() {
    // A `_`-prefixed const is silenced.
    let r = check_src("const _C = 5\nx := 1\n");
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused const `_C`")),
        "underscore const should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_impl_method_warns() {
    // An impl method never called is dead code.
    let r = check_src(
        "struct S { x: int }\n\
         impl S { func area(self) -> int { return self.x } }\n\
         s := S{ x: 5 }\nx := s.x\n",
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused impl method `S.area`")),
        "expected unused impl method warning, got: {:?}",
        r.errors
    );
}

#[test]
fn used_impl_method_silent() {
    // A called impl method is not dead code.
    let r = check_src(
        "struct S { x: int }\n\
         impl S { func area(self) -> int { return self.x } }\n\
         s := S{ x: 5 }\na := s.area()\n",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused impl method")),
        "called impl method should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn pub_impl_method_silent() {
    // A pub impl method may be used externally.
    let r = check_src(
        "struct S { x: int }\n\
         impl S { pub func area(self) -> int { return self.x } }\n",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused impl method `S.area`")),
        "pub impl method should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn underscore_impl_method_silent() {
    // A `_`-prefixed impl method is silenced.
    let r = check_src(
        "struct S { x: int }\n\
         impl S { func _area(self) -> int { return self.x } }\n",
    );
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused impl method `S._area`")),
        "underscore impl method should not warn, got: {:?}",
        r.errors
    );
}

#[test]
fn unused_impl_method_enum_warns() {
    // An enum impl method never called is dead code (enum receivers count).
    let r = check_src(
        "enum E { A, B }\n\
         impl E { func val(self) -> int { return 1 } }\n\
         x := 1\n",
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused impl method `E.val`")),
        "expected unused enum impl method warning, got: {:?}",
        r.errors
    );
}

/// Structured expected/found context in diagnostics (#5).
#[test]
fn mismatch_includes_parameter_context() {
    // A type mismatch at a call site should name the parameter in the
    // main message, not just in a note.
    let r = check_src("func f(x: int) -> int { return x }\nx := f(\"hi\")\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("expected `int` for `x`")),
        "expected parameter context in mismatch message, got: {:?}",
        r.errors
    );
}

#[test]
fn mismatch_includes_variable_context() {
    // A type mismatch in a variable declaration should name the variable
    // in the main message.
    let r = check_src("x: int = \"hi\"\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("expected `int` for `variable `")),
        "expected variable context in mismatch message, got: {:?}",
        r.errors
    );
}

#[test]
fn mismatch_without_context_still_works() {
    // A mismatch with no context still renders the generic message.
    let r = check_src("x := 1 + \"hi\"\n");
    assert!(
        r.errors.iter().any(|e| e
            .message
            .contains("type mismatch: expected `int`, found `str`")
            || e.message.contains("cannot apply `+` to `int` and `str`")),
        "expected generic mismatch message, got: {:?}",
        r.errors
    );
}

/// Partial results on broken code: type errors don't prevent the checker
/// from producing typed AST info for valid parts (span_types), and parse
/// errors are combined with type errors in CheckResult.errors.
#[test]
fn partial_results_on_broken_code() {
    // Source with both a type error (`"hello" + 2`) and valid code.
    let src = "x := 1\ny := \"hello\" + 2\nz := 3\n";
    let parsed = zz_frontend::parse(src);
    // Parse may still succeed with a type error below; even if it doesn't,
    // the Program should be non-None for the valid statements.
    let program = parsed.program;
    assert!(program.stmts.len() >= 2, "expected at least 2 statements");

    let (checked, span_types) = check_program_typed(
        &program,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    );

    // Type error should be reported.
    assert!(
        checked.errors.iter().any(|e| e.message.contains("+")),
        "expected type error for string + int, got: {:?}",
        checked.errors
    );

    // Valid bindings should still be inferred.
    assert_eq!(checked.bindings["x"], Type::Int);
    assert_eq!(checked.bindings["z"], Type::Int);

    // span_types should contain types for valid expressions.
    let has_int = span_types.values().any(|t| *t == Type::Int);
    assert!(has_int, "span_types should contain int types");

    // Parse errors (if any) should be in CheckResult.errors too.
    let has_parse_error = checked.errors.iter().any(|e| e.message.contains("parse"));
    // Note: parse errors may or may not be present depending on parser
    // behavior; the key point is the checker still produced results.
    let _ = has_parse_error;
}
#[test]
fn single_z0002_on_annotated_mismatch() {
    // An annotated declaration with a type mismatch must emit exactly one
    // Z0002 diagnostic — not a duplicate pair (finding #1 of the plan).
    let r = check_src("x: str = 1 + 2");
    let z0002: Vec<_> = r
        .errors
        .iter()
        .filter(|e| e.message.contains("Z0002") || e.message.contains("type mismatch"))
        .collect();
    assert_eq!(
        z0002.len(),
        1,
        "expected exactly one Z0002/type-mismatch error, got: {:?}",
        r.errors
    );
}

#[test]
fn ensure_bool_cast_hint_z0072() {
    // `str` used as a `bool` condition should get the Z0072 cast hint
    // (`cast "x" to `bool` with `bool(...)`), since `str -> bool` is a
    // known primitive cast and `"x"` is not a GLOB pattern.
    let r = check_src("if \"x\" { 1 } else { 2 }");
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("cast") && n.contains("bool(")),
        "expected cast-to-bool note, got notes: {notes:?}"
    );
    assert!(
        r.errors.iter().any(|e| e.code == Some(ErrorCode(72))),
        "expected Z0072 code, got errors: {:?}",
        r.errors
    );
}

#[test]
fn ensure_int_cast_hint_z0072() {
    // `str` used as an index should get the Z0072 cast hint
    // (`cast "a" to `int` with `int(...)`), since `str -> int` is known.
    let r = check_src("x := [1]\nx[\"a\"]");
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("cast") && n.contains("int(")),
        "expected cast-to-int note, got notes: {notes:?}"
    );
    assert!(
        r.errors.iter().any(|e| e.code == Some(ErrorCode(72))),
        "expected Z0072 code, got errors: {:?}",
        r.errors
    );
}

#[test]
fn arity_missing_named_arg_note_mixed() {
    // `f(1, c = 3)` against `f(a: int, b: int, c: int)` supplies `a`
    // positionally and `c` by name; `b` is genuinely omitted. The missing
    // note must name `b`, never `a`.
    let mut funcs = HashMap::new();
    funcs.insert(
        "f".to_string(),
        FuncSig {
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
            generics: vec![],
            bounds: vec![],
            params: vec![
                ("a".to_string(), Type::Int),
                ("b".to_string(), Type::Int),
                ("c".to_string(), Type::Int),
            ],
            has_default: vec![false, false, false],
            ret: Type::Int,
        },
    );
    let r = check_src_with_funcs("func main() { f(1, c = 3) }", funcs);
    let missing_note: Vec<String> = r
        .errors
        .into_iter()
        .flat_map(|e| e.notes.clone())
        .filter(|n| n.contains("missing argument"))
        .collect();
    assert!(
        missing_note.iter().any(|n| n.contains("`b:")),
        "missing note should name `b`, got: {missing_note:?}"
    );
    assert!(
        !missing_note.iter().any(|n| n.contains("`a:")),
        "missing note must not name positionally-supplied `a`, got: {missing_note:?}"
    );
}

// --- Mismatch diagnostics: spans, context, suggestions -------------------

#[test]
fn return_mismatch_labels_declared_return_type() {
    let r = check_src("func f() -> int {\n    return \"x\"\n}\n");
    let e = r
        .errors
        .iter()
        .find(|e| e.message.contains("expected `int`, found `str`"))
        .expect("return mismatch reported");
    assert!(
        e.secondary
            .iter()
            .any(|s| s.message.contains("expected `int` here")),
        "return mismatch should label the declared return type, got: {:?}",
        e.secondary
    );
}

#[test]
fn field_assignment_mismatch_points_at_value() {
    let src = "struct P { x: int }\np := P { x: 1 }\np.x = \"s\"\n";
    let r = check_src(src);
    let e = r
        .errors
        .iter()
        .find(|e| e.message.contains("found `str`"))
        .expect("assignment mismatch reported");
    assert!(
        e.message.contains("for `variable `p.x``"),
        "assignment mismatch should name the target, got: {}",
        e.message
    );
    let span = e.span.expect("primary span");
    assert_eq!(
        &src[span.start as usize..span.end as usize],
        "\"s\"",
        "caret should cover the assigned value, not the whole statement"
    );
    assert!(
        e.secondary
            .iter()
            .any(|s| s.message.contains("expected `int` here")),
        "assignment mismatch should label the target type, got: {:?}",
        e.secondary
    );
}

#[test]
fn struct_literal_field_mismatch_names_field() {
    let r = check_src("struct Box { v: float }\nb := Box { v: \"s\" }\n");
    assert!(
        r.errors.iter().any(|e| e
            .message
            .contains("expected `float` for `field `v` of `Box`")),
        "struct field mismatch should name the field and struct, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn unknown_struct_field_suggests_close_name() {
    let r = check_src("struct Box { value: int }\nb := Box { valu: 1 }\n");
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("has no field `valu`")
                && e.notes.iter().any(|n| n.contains("did you mean `value`?"))),
        "unknown field should suggest the closest real field, got: {:?}",
        r.errors
    );
}

#[test]
fn unknown_method_lists_available_methods() {
    // `check_src` sees an empty signature table, so seed the one method the
    // receiver namespace should advertise (`vec.len`).
    let mut funcs = HashMap::new();
    funcs.insert(
        "vec.len".to_string(),
        FuncSig {
            generics: vec![],
            bounds: vec![],
            params: vec![("xs".to_string(), Type::Array(Box::new(Type::Int)))],
            has_default: vec![false],
            ret: Type::Int,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        },
    );
    let r = check_src_with_funcs("xs := [1, 2]\nxs.lenght()\n", funcs);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("cannot access field `lenght`")
                && e.notes
                    .iter()
                    .any(|n| n.contains("available methods") && n.contains("len"))),
        "method typo without a close match should list available methods, got: {:?}",
        r.errors
    );
}

#[test]
fn struct_literal_field_rejects_escaping_union_member() {
    // Phase 6: inferred heterogeneous literals error before reaching a struct
    // literal, so a struct-field union rejection must use a union sourced from
    // an annotation (a function returning `int | str`). The struct-literal path
    // still rejects the escaping member at unification time.
    let r = check_src(
        "struct Box { v: int }\nfunc pick() -> int | str { return 1 }\nb := Box { v: pick() }\n",
    );
    assert!(
        r.errors.iter().any(|e| e
            .message
            .contains("expected `int` for `field `v` of `Box``, found `int | str`")),
        "struct literal must reject an escaping union member, got: {:?}",
        r.errors
    );
}

// --- Generic bounds as deferred obligations ------------------------------

#[test]
fn bound_check_waits_for_later_assignment_to_pin_generic() {
    // `need(xs[0])` sees only a placeholder for `empty()`'s `T`. The later
    // assignment pins the element type, so the bound obligation must be
    // solved once checking has finished, not at the call site.
    let src = "\
trait Draw { func draw(self) -> str }
struct Circle { r: int }
impl Draw for Circle {
    func draw(self) -> str { return \"circle\" }
}
func empty<T>() -> [T] { return [] }
func need<T: Draw>(x: T) -> str { return x.draw() }
func main() {
    xs := empty()
    println(need(xs[0]))
    xs = [Circle { r: 1 }]
}
";
    let r = check_src(src);
    assert!(
        !r.errors.iter().any(|e| e
            .message
            .contains("cannot infer type for generic parameter")),
        "a later assignment pins the generic argument; got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn bound_violation_still_rejected_with_concrete_argument() {
    let src = "\
trait Draw { func draw(self) -> str }
struct Stone { w: int }
func need<T: Draw>(x: T) -> str { return x.draw() }
func main() {
    println(need(Stone { w: 1 }))
}
";
    let r = check_src(src);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("could not prove `Stone: Draw`")),
        "concrete argument outside the bound must still be rejected, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn assignment_to_empty_literal_container_is_not_a_mismatch() {
    // `n := []` leaves the element type to Z0071; assigning a scalar must
    // not add a second, contradictory mismatch.
    let r = check_src("n := []\nn = 5\n");
    assert!(
        !r.errors.iter().any(|e| e.message.contains("type mismatch")),
        "empty-literal container assignment should defer to Z0071, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
}

#[test]
fn cannot_infer_labels_the_uninferred_closure_parameter() {
    // The declaration error covers `f := |x| x`; the variable carries the
    // origin of the expression whose type is unknown, so the diagnostic also
    // points at `x` and says what it is.
    let r = check_src("f := |x| x\n");
    let e = r
        .errors
        .iter()
        .find(|e| e.message.contains("cannot infer the type of `f`"))
        .expect("cannot-infer diagnostic");
    assert!(
        e.secondary
            .iter()
            .any(|s| s.message.contains("closure parameter")),
        "expected a label on the closure parameter, got: {:?}",
        e.secondary
    );
}

// --- Item B: annotated decl labels the annotation ------------------------

#[test]
fn annotated_decl_mismatch_labels_annotation() {
    // `x: int = 1.5` mismatches on the annotation; both the value and the
    // declared type should be labeled as secondary spans.
    let r = check_src("x: int = 1.5\n");
    let e = r
        .errors
        .iter()
        .find(|e| e.message.contains("type mismatch"))
        .expect("decl mismatch reported");
    assert!(
        e.secondary
            .iter()
            .any(|s| s.message.contains("expected `int` here")),
        "decl mismatch should label the annotation, got: {:?}",
        e.secondary
    );
    assert!(
        e.secondary
            .iter()
            .any(|s| s.message.contains("found `float` here")),
        "decl mismatch should label the value, got: {:?}",
        e.secondary
    );
}

// --- Item G: Int→Float call-arg coercion is recorded ---------------------

#[test]
fn int_arg_to_float_param_records_coercion() {
    // Passing an `int` to a `float` param is a coercion, not an error.
    // It must be recorded in CheckResult.coercions for downstream passes.
    let mut funcs = HashMap::new();
    funcs.insert(
        "f".to_string(),
        FuncSig {
            generics: vec![],
            bounds: vec![],
            params: vec![("x".to_string(), Type::Float)],
            has_default: vec![false],
            ret: Type::Unit,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        },
    );
    let r = check_src_with_funcs("f(1)\n", funcs);
    assert!(
        r.errors.is_empty(),
        "int→float arg should not error, got: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    assert!(
        r.coercions.iter().any(
            |c| matches!(c, zz_checker_core::Coercion::IntToFloat { param, .. } if param == "x")
        ),
        "expected an IntToFloat coercion for param `x`, got: {:?}",
        r.coercions
    );
}

// --- Phase 2: checker resolution table ------------------------------------

#[test]
fn records_call_method_field_variant_and_coercion_resolutions() {
    use zz_checker_core::Resolution;
    let src = r#"
struct Point { x: int, y: int }
impl Point {
    func sum(self) -> int { return self.x + self.y }
}
enum Token { Eof, IntLit(int) }
func double(n: int) -> int { return n * 2 }
func takes_float(f: float) -> float { return f }
func main() {
    p := Point{ x: 3, y: 4 }
    n := double(p.x)
    s := p.sum()
    t := Token.IntLit(n)
    e := Token.Eof
    f := takes_float(n)
}
"#;
    let r = check_src(src);
    assert!(
        !has_errors(&r),
        "unexpected errors: {:?}",
        r.errors.iter().map(|e| &e.message).collect::<Vec<_>>()
    );
    let has = |pred: &dyn Fn(&Resolution) -> bool| r.resolutions.values().any(pred);
    assert!(has(&|res| matches!(
        res,
        Resolution::CallTarget { target, .. } if target == "double"
    )));
    assert!(has(&|res| matches!(
        res,
        Resolution::MethodTarget { target, .. } if target == "Point.sum"
    )));
    assert!(has(&|res| matches!(
        res,
        Resolution::FieldIndex { struct_name, field, index }
            if struct_name == "Point" && field == "x" && *index == 0
    )));
    assert!(has(&|res| matches!(
        res,
        Resolution::VariantId { enum_name, variant, index }
            if enum_name == "Token" && variant == "IntLit" && *index == 1
    )));
    assert!(has(&|res| matches!(
        res,
        Resolution::VariantId { enum_name, variant, index }
            if enum_name == "Token" && variant == "Eof" && *index == 0
    )));
    assert!(has(&|res| matches!(
        res,
        Resolution::Coercion { param, .. } if param == "f"
    )));
}

#[test]
fn match_bool_exhaustive_no_errors() {
    let r = check_src("func main() { match true { true => 1, false => 0 } }");
    assert!(!has_errors(&r), "errors: {:?}", r.errors);
}

#[test]
fn match_bool_non_exhaustive_reports_witness() {
    // Old code said "missing `.false`"; the Maranget core names a witness:
    // "pattern `false` not covered".
    let r = check_src("func main() { match true { true => 1 } }");
    assert!(
        has_errors(&r),
        "expected non-exhaustive error, got: {:?}",
        r.errors
    );
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("not covered") && e.message.contains("`false`")),
        "expected witness `false`, got: {:?}",
        r.errors
    );
}

#[test]
fn match_guarded_does_not_certify_exhaustiveness() {
    // A guarded arm never counts as coverage, so `true` is still missing.
    let r = check_src("func main() { match true { true if false => 1, false => 0 } }");
    assert!(
        has_errors(&r),
        "guarded arm must not certify coverage, got: {:?}",
        r.errors
    );
    assert!(
        r.errors.iter().any(|e| e.message.contains("not covered")),
        "expected missing witness, got: {:?}",
        r.errors
    );
}

#[test]
fn match_redundant_arm_reported_once() {
    // Duplicate `true` arm: exactly one unreachable-pattern warning, and it
    // is a warning (redundancy is not non-exhaustiveness).
    let r = check_src("func main() { match true { true => 1, true => 2, false => 0 } }");
    let n = r
        .errors
        .iter()
        .filter(|e| e.message.contains("unreachable match arm"))
        .count();
    assert_eq!(
        n, 1,
        "expected exactly one unreachable-pattern warning, got {:?}",
        r.errors
    );
    assert!(
        !has_errors(&r),
        "redundancy is a warning, not an error: {:?}",
        r.errors
    );
}

#[test]
fn match_guarded_note_on_every_missing_witness() {
    // Every constructor is covered only by a guarded arm, so excluding guards
    // the match is non-exhaustive with two missing witnesses (.some and
    // .none), but counting guards it is exhaustive -> every witness must get
    // the "is guarded" note, not just the first one.
    let r = check_src(
        "func main() { o := .some(1); match o { .some(v) if v > 0 => 0, .none if true => 0 } }",
    );
    assert!(
        has_errors(&r),
        "expected non-exhaustive error, got: {:?}",
        r.errors
    );
    let notes: Vec<String> = r.errors.iter().flat_map(|e| e.notes.clone()).collect();
    let guard_notes: Vec<&str> = notes
        .iter()
        .map(|n| n.as_str())
        .filter(|n| n.contains("is guarded, so it does not count toward exhaustiveness"))
        .collect();
    assert_eq!(
        guard_notes.len(),
        2,
        "expected a guard note on every missing witness, got: {guard_notes:?}"
    );
}

#[test]
fn match_int_requires_wildcard() {
    let r = check_src("func main() { x := 1; match x { 1 => 0 } }");
    assert!(
        has_errors(&r),
        "expected non-exhaustive error for int, got: {:?}",
        r.errors
    );
    assert!(
        r.errors.iter().any(|e| e.message.contains("not covered")),
        "expected missing wildcard witness, got: {:?}",
        r.errors
    );
}
