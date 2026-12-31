//! Function generation, signatures, and struct declarations.

use zz_frontend::ast::{Block, Param, Stmt};

use super::*;

impl Lowerer {
    /// Emit a function definition, bracketed with `#line` directives when the
    /// function has a user source location.
    pub(crate) fn emit_function(&self, fname: &str, params: &[Param], block: &Block) -> String {
        let mut o = String::new();
        let loc = self.fn_locations.get(fname);
        if let Some(loc) = loc {
            super::push_line_directive(&mut o, loc);
        }
        o.push_str(&self.emit_function_inner(fname, params, block));
        if loc.is_some() {
            super::push_generated_line(&mut o);
        }
        o
    }

    fn emit_function_inner(&self, fname: &str, params: &[Param], block: &Block) -> String {
        // Two function shapes:
        //   - Regular funcs: `static zz_value zz_fn_<mangled>(zz_value*, size_t)`
        //   - Impl methods:  `static zz_value zz_fn_<mangled>(<struct>* self, zz_value*, size_t)`
        //     The struct-typed `self` is passed by pointer so unboxed
        //     structs (no `zz_value` overhead) are passed efficiently and
        //     field access in the body lowers to raw C `(self).field`.
        // `is_impl_method` requires the `{Type}.{method}` name shape, not
        // just a struct first param (free functions take structs too).
        let is_impl_method = self.is_impl_method(fname);
        let cname = format!("zz_fn_{}", mangle(fname));
        let mut o = String::new();
        // Pure-ZZ stdlib functions are declared non-static in `zz_stdlib.h`
        // (embedded via RUNTIME_H in every TU). Emitting their bodies as
        // `static` here would conflict ("static declaration follows non-static
        // declaration"), so use empty linkage to match the header. Non-stdlib
        // functions keep `static` linkage (or weak/unit mode from link_kw).
        let linkage = if stdlib_func_names().contains(fname) {
            ""
        } else {
            self.link_kw()
        };
        let first_struct_type = if is_impl_method {
            self.tp
                .funcs
                .get(fname)
                .and_then(|sig| sig.params.first().map(|(_, t)| t.clone()))
                .filter(|t| matches!(t, zz_checker::Type::Struct(_, _)))
                .map(|t| self.type_to_c(&t))
        } else {
            None
        };
        let signature = if let Some(ref sct) = first_struct_type {
            format!(
                "{} zz_value {cname}({sct} *self, zz_value *args, size_t argc) {{\n",
                linkage
            )
        } else {
            format!(
                "{} zz_value {cname}(zz_value *args, size_t argc) {{\n",
                linkage
            )
        };
        o.push_str(&signature);
        o.push_str("    (void)argc;\n");
        // Per-function bump arena: every NonEscaping allocation in this
        // body is bump-allocated here and reclaimed in O(1) at every return
        // path via the `cleanup(zz_arena_destroy)` attribute. Escaping
        // values (returned, stored globally, captured in closures) still
        // go to the ARC heap — never the arena — so the cleanup can never
        // free a live value. Loop sub-arenas take priority for per-iteration
        // reset; `_func_arena` catches everything else.
        o.push_str("    zz_arena _func_arena __attribute__((cleanup(zz_arena_destroy)));\n");
        o.push_str("    zz_arena_init(&_func_arena, 65536);\n");
        // Recursion guard: trap before executing the body when the active
        // call depth exceeds the VM limit, mirroring the VM-side guard so
        // deep recursion yields a catchable `error:` instead of C-stack
        // exhaustion on AOT. The `cleanup` attribute on the guard variable
        // decrements the counter on every return path (normal, `return`,
        // or trapped), so depth stays balanced without instrumenting every
        // return site.
        o.push_str("    if (zz_recursion_enter() != 0) { fprintf(stderr, \"zz error: recursion depth limit (50000) exceeded\\n\"); exit(1); }\n");
        o.push_str("    int zz_recursion_guard_var __attribute__((cleanup(zz_recursion_exit_guard))) = 0;\n");
        // Per-green-closure arena: cells for green closure locals that don't
        // escape are allocated from here. The arena is freed when the green
        // closure is destroyed, avoiding per-cell mallocs and reducing heap
        // fragmentation. Fresh cells (fresh=true) still use malloc for
        // per-execution semantics; captured/non-fresh cells use the arena.
        o.push_str("    zz_arena _green_arena __attribute__((cleanup(zz_arena_destroy)));\n");
        o.push_str("    zz_arena_init(&_green_arena, 256);\n");
        let mut names = NameCtx::new();
        // Scope typed-AST lookups to this function: spans repeat across
        // modules, so lookups must pair them with the enclosing item.
        names.current_scope = fname.to_string();
        // `self` copy-back state is per-function: reset at entry, then set
        // below when the receiver is bound (impl methods only).
        self.impl_self_lvalue.replace(None);
        // Module-level globals are visible inside every function.
        // Locals (params + body decls) shadow them via the stack.
        self.seed_globals(&mut names);
        // Scalar-specialized callees lower to raw C calls anywhere in
        // this body (including top-level code and closures).
        self.seed_scalar_fns(&mut names);
        // Bindings captured by a nested closure literal become shared heap
        // cells (match VM by-reference capture semantics).
        {
            let param_names: Vec<String> = params.iter().map(|p| p.name.name.clone()).collect();
            names.capture_set = self.body_capture_set(&param_names, block);
        }
        // Unboxed `_u` variant: scalar params/return alongside the boxed
        // entry point. Capture analysis ran in `compute_specialized`, so a
        // member here provably has plain scalar params.
        if self.specialized.contains(fname) {
            debug_assert!(
                !names
                    .capture_set
                    .iter()
                    .any(|c| params.iter().any(|p| &p.name.name == c)),
                "specialized {fname} must not capture params"
            );
            return self.emit_specialized_pair(fname, params, block);
        }
        // Look up the function's parameter types from the type checker.
        // Used to register each param under its actual C type so
        // subsequent expression lowering (field access, binop, ...)
        // produces the right shape.
        let param_types: Vec<zz_checker::Type> = self
            .tp
            .funcs
            .get(fname)
            .map(|sig| sig.params.iter().map(|(_, t)| t.clone()).collect())
            .unwrap_or_else(|| params.iter().map(|_| zz_checker::Type::Unit).collect());
        // Builtin types (`str`, `int`, `float`, `bool`) use the regular
        // function-call convention: `zz_fn_X(zz_value *args, size_t argc)`
        // where the receiver lives in `args[0]`, not as a `*self` pointer.
        // User structs use `zz_fn_X(<struct>* self, zz_value*, size_t)`.
        let is_builtin_impl_method = is_impl_method
            && matches!(
                param_types.first(),
                Some(
                    zz_checker::Type::Str
                        | zz_checker::Type::Int
                        | zz_checker::Type::Float
                        | zz_checker::Type::Bool
                )
            );
        let arg_offset: usize = if is_impl_method && !is_builtin_impl_method {
            1
        } else {
            0
        };
        for (i, p) in params.iter().enumerate() {
            let pt = param_types
                .get(i)
                .cloned()
                .unwrap_or(zz_checker::Type::Unit);
            // Track checker types for method dispatch on params (e.g.
            // boxed-struct receivers inside function bodies).
            names.checker_types.insert(p.name.name.clone(), pt.clone());
            // The first param of an impl method is the receiver. For user
            // structs it is passed as `*self` pointer; for builtin types it
            // lives in `args[0]` as a `zz_value`.
            if is_impl_method && i == 0 && !is_builtin_impl_method {
                let ctype = self.type_to_c(&pt);
                if names.capture_set.contains(&p.name.name) {
                    // Captured receiver: heap cell so closures share it.
                    let n = names.bump_counter();
                    let ptr = format!("_cell{n}");
                    let deref = NameCtx::owner_deref(&ptr);
                    o.push_str(&format!(
                        "    {ctype} *{ptr} = ({ctype}*)malloc(sizeof({ctype}));\n"
                    ));
                    o.push_str(&format!("    {deref} = *self;\n"));
                    names.enter_cell(&p.name.name, &ptr, &deref, &ctype, n);
                    self.impl_self_lvalue.replace(Some(deref));
                } else {
                    let cid = names.enter_with_type(&p.name.name, &ctype);
                    o.push_str(&format!("    {ctype} {cid} = *self;\n"));
                    self.impl_self_lvalue.replace(Some(cid));
                }
            } else {
                // Non-self params always live in the `args[]` array
                // which holds `zz_value`s. Keep them as `zz_value`
                // (boxed) — scalar unboxing happens at point of use
                // via `scalar_operand_type` / `box_scalar_operand`.
                if names.capture_set.contains(&p.name.name) {
                    // Captured param: heap cell shared with closures.
                    let n = names.bump_counter();
                    let ptr = format!("_cell{n}");
                    let deref = NameCtx::owner_deref(&ptr);
                    o.push_str(&format!(
                        "    zz_value *{ptr} = (zz_value*)malloc(sizeof(zz_value));\n"
                    ));
                    o.push_str(&format!(
                        "    {deref} = args[{idx}];\n",
                        idx = i - arg_offset
                    ));
                    names.enter_cell(&p.name.name, &ptr, &deref, "zz_value", n);
                } else {
                    let cid = names.enter(&p.name.name);
                    // DB handles must drop their share on function exit
                    // (callee-owned). Non-DB params are caller-managed:
                    // the caller clones/retains and releases them, so the
                    // callee does NOT attach a cleanup attribute.
                    let db_attr = if matches!(&pt, zz_checker::Type::Db) {
                        " __attribute__((cleanup(zz_db_value_cleanup)))"
                    } else {
                        ""
                    };
                    // Coerce the boxed argument to the declared param type so a
                    // call like `math.log(1)` (int arg, float param) reads a
                    // valid `.f` instead of uninitialized memory. The VM coerces
                    // through `to_float` on every binop/comparison; native
                    // compiled bodies read the tagged union directly, so the
                    // coercion must happen once at entry. `zz_float_widen` is a
                    // no-op for an already-float arg, so only int→float costs a
                    // store. Matches `Type::Float`; other scalar types (int)
                    // keep the raw `.i` read and need no coercion here.
                    let coerce = matches!(&pt, zz_checker::Type::Float);
                    let cast = if coerce {
                        format!(
                            "    if ({cid}.tag == ZZ_INT) {{ {cid} = zz_float_widen({cid}); }}\n"
                        )
                    } else {
                        String::new()
                    };
                    o.push_str(&format!(
                        "    zz_value {cid}{db_attr} = args[{idx}];\n{cast}",
                        idx = i - arg_offset
                    ));
                }
            }
        }
        // Bit of per-function state for `defer` support: a fixed-size array
        // of registered defer-site indices + LIFO counter.
        self.emit_body_tail(block, &mut names, &mut o, "zz_unit()");
        o
    }

    /// Emit the shared function-body tail: per-function `defer` state,
    /// the body block, the LIFO defer runner, and the fall-through return.
    ///
    /// Named functions fall through with `unit`; a value leaves only via
    /// `return`. `unit_ret` is that fall-through `unit` (`zz_unit()` for
    /// boxed functions, scalar zero for `_u` ones).
    pub(crate) fn emit_body_tail(
        &self,
        block: &Block,
        names: &mut NameCtx,
        o: &mut String,
        unit_ret: &str,
    ) {
        o.push_str("    int __defers[32];\n");
        o.push_str("    int __defer_n = 0;\n");
        let mut body_out = String::new();
        self.emit_func_block(block, names, &mut body_out, false);
        o.push_str(&body_out);
        self.emit_defer_runner(o);
        // Function parameters are released by their `cleanup(zz_release)`
        // attributes at every return path (see `emit_function`), so the
        // epilogue only handles `self` write-back and fall-through.
        // Copy `self` back to the caller's storage so mutations made inside
        // an impl method persist to the receiver (`c.inc()` mutating `c`).
        // `self` was copied into a local at entry; this writes the final
        // local value back through the `*self` pointer. No-op for functions
        // that don't mutate `self` (copies the same value back).
        if let Some(ref lvalue) = self.impl_self_lvalue.borrow().as_ref() {
            o.push_str(&format!("    *self = {lvalue};\n"));
        }
        // Fall-through return: named functions do not return their tail
        // expression, so anything not covered by `return` is `unit`.
        o.push_str(&format!("    return {unit_ret};\n"));
        o.push_str("}\n\n");
    }

    /// Emit the LIFO defer runner for snippets registered in
    /// `defer_slots` (drains the shared list).
    pub(crate) fn emit_defer_runner(&self, o: &mut String) {
        // Defer runner: executes registered deferred expressions in LIFO
        // order at function scope exit (before the implicit return + arena
        // reset below).
        let mut slots = self.defer_slots.borrow_mut();
        if !slots.is_empty() {
            o.push_str("    for (int __dk = __defer_n - 1; __dk >= 0; __dk--) {\n");
            o.push_str("        switch (__defers[__dk]) {\n");
            let snap: Vec<String> = std::mem::take(&mut *slots);
            for (idx, snippet) in snap.iter().enumerate() {
                o.push_str(&format!("        case {idx}:\n"));
                o.push_str(snippet);
                o.push_str("\n            break;\n");
            }
            o.push_str("        default: break;\n");
            o.push_str("        }\n");
            o.push_str("    }\n");
        }
    }

    /// Emit a scalar-specialized pair: the unboxed `zz_fn_<m>_u` variant
    /// (raw C scalar params/return, same body) plus the boxed entry point
    /// delegating to it (unbox args → call → box result). Callers with
    /// scalar-provable args route to `_u` directly; first-class values,
    /// indirect calls, and the entry stub keep using the boxed symbol.
    pub(crate) fn emit_specialized_pair(
        &self,
        fname: &str,
        params: &[Param],
        block: &Block,
    ) -> String {
        let cname = format!("zz_fn_{}", mangle(fname));
        let sig = self
            .tp
            .funcs
            .get(fname)
            .cloned()
            .unwrap_or_else(|| zz_checker::FuncSig {
                generics: Vec::new(),
                bounds: Vec::new(),
                params: Vec::new(),
                has_default: Vec::new(),
                ret: zz_checker::Type::Unit,
                is_extern: false,
                readonly: false,
                extern_c_symbol: None,
            });
        // Eligibility was proven in `compute_specialized`: every param and
        // the return map to a C scalar type here.
        let ret_c = Self::scalar_ctype(&sig.ret).unwrap_or("zz_value");
        let ptypes: Vec<&'static str> = sig
            .params
            .iter()
            .map(|(_, t)| Self::scalar_ctype(t).unwrap_or("zz_value"))
            .collect();
        let box_ctor = |c: &str| match c {
            "double" => "zz_float",
            "bool" => "zz_bool",
            "int64_t" => "zz_int",
            "zz_value" => "",
            _ => "zz_int",
        };
        let zero = match ret_c {
            "double" => "0.0",
            "bool" => "false",
            _ => "0",
        };

        // --- `_u` variant: scalar params, scalar return, same body. ---
        let mut o = String::new();
        let pdecls: Vec<String> = ptypes
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{t} __p{i}"))
            .collect();
        let psig = if pdecls.is_empty() {
            "void".to_string()
        } else {
            pdecls.join(", ")
        };
        let linkage = if stdlib_func_names().contains(fname) {
            ""
        } else {
            self.link_kw()
        };
        o.push_str(&format!("{} {ret_c} {cname}_u({psig}) {{\n", linkage));
        // Per-function bump arena for the `_u` variant — same rationale as
        // the boxed entry point: NonEscaping allocations are bump-allocated
        // here and reclaimed in O(1) at return via cleanup attribute.
        o.push_str("    zz_arena _func_arena __attribute__((cleanup(zz_arena_destroy)));\n");
        o.push_str("    zz_arena_init(&_func_arena, 65536);\n");
        // Recursion guard on the scalar-specialized variant too, mirroring
        // the boxed entry point so deep recursion traps on both paths.
        o.push_str("    if (zz_recursion_enter() != 0) { fprintf(stderr, \"zz error: recursion depth limit (50000) exceeded\\n\"); exit(1); }\n");
        o.push_str("    int zz_recursion_guard_var __attribute__((cleanup(zz_recursion_exit_guard))) = 0;\n");
        let mut names = NameCtx::new();
        names.in_monomorphized_body = true;
        names.current_scope = fname.to_string();
        self.seed_globals(&mut names);
        self.seed_scalar_fns(&mut names);
        // Captured locals (not params — those exclude specialization)
        // need shared heap cells exactly like the boxed path, or nested
        // closures silently lose their environment (NULL env).
        {
            let param_names: Vec<String> = params.iter().map(|p| p.name.name.clone()).collect();
            names.capture_set = self.body_capture_set(&param_names, block);
        }
        for (i, p) in params.iter().enumerate() {
            let ctype = ptypes.get(i).copied().unwrap_or("zz_value");
            if let Some((_, pt)) = sig.params.get(i) {
                names.checker_types.insert(p.name.name.clone(), pt.clone());
            }
            let cid = names.enter_with_type(&p.name.name, ctype);
            o.push_str(&format!("    {ctype} {cid} = __p{i};\n"));
        }
        *self.unboxed_ret.borrow_mut() = Some(ret_c);
        self.emit_body_tail(block, &mut names, &mut o, zero);
        *self.unboxed_ret.borrow_mut() = None;

        // --- Boxed entry point: unbox args, delegate, box result. ---
        o.push_str(&format!(
            "{} zz_value {cname}(zz_value *args, size_t argc) {{\n",
            linkage
        ));
        o.push_str("    (void)argc;\n");
        let unboxes: Vec<String> = ptypes
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if *t == "zz_value" {
                    // Refcounted param: pass the boxed zz_value through directly.
                    format!("args[{i}]")
                } else {
                    format!("(args[{i}]).{}", Self::scalar_field(t))
                }
            })
            .collect();
        let call = if unboxes.is_empty() {
            format!("{cname}_u()")
        } else {
            format!("{cname}_u({})", unboxes.join(", "))
        };
        let ctor = box_ctor(ret_c);
        if ctor.is_empty() {
            o.push_str(&format!("    return {call};\n}}\n\n"));
        } else {
            o.push_str(&format!("    return {ctor}({call});\n}}\n\n"));
        }
        o
    }

    /// Generate C typedefs for all reachable structs, in dependency order.
    pub(crate) fn lower_structs_preamble(&self) -> String {
        let mut preamble = String::new();
        let mut emitted = std::collections::HashSet::new();
        let locs: std::collections::HashMap<String, zz_hir::SourceLoc> = self
            .tp
            .stmts()
            .iter()
            .filter_map(|s| match s {
                Stmt::Struct { name, node_id, .. } => self
                    .tp
                    .source_locations
                    .get(node_id)
                    .map(|loc| (name.join("."), loc.clone())),
                _ => None,
            })
            .collect();

        // Emit structs in dependency order (topological sort).
        fn emit_struct<'a>(
            name: &'a str,
            tp: &'a zz_hir::TypedProgram,
            is_unboxed: &dyn Fn(&str) -> bool,
            locs: &std::collections::HashMap<String, zz_hir::SourceLoc>,
            emitted: &mut std::collections::HashSet<String>,
            preamble: &mut String,
        ) {
            if emitted.contains(name) {
                return;
            }
            if let Some(sig) = tp.structs.get(name) {
                // Emit dependencies first.
                for (_, field_type) in &sig.fields {
                    if let zz_checker::Type::Struct(dep_name, _) = field_type {
                        if is_unboxed(dep_name) {
                            emit_struct(dep_name, tp, is_unboxed, locs, emitted, preamble);
                        }
                    }
                }
                // Emit this struct.
                let loc = locs.get(name);
                if let Some(loc) = loc {
                    super::push_line_directive(preamble, loc);
                }
                preamble.push_str("typedef struct {\n");
                for (field_name, field_type) in &sig.fields {
                    let c_type = match field_type {
                        zz_checker::Type::Int => "int64_t".to_string(),
                        zz_checker::Type::Float => "double".to_string(),
                        zz_checker::Type::Bool => "bool".to_string(),
                        zz_checker::Type::Struct(n, _) if is_unboxed(n) => {
                            format!("zz_struct_{}", mangle(n))
                        }
                        _ => "zz_value".to_string(),
                    };
                    preamble.push_str(&format!("    {} {};\n", c_type, field_name));
                }
                // Mangle the struct's own C typedef name so namespaced
                // structs (e.g. `mod.Rectangle`) emit a single valid
                // identifier (`zz_struct_mod__Rectangle`) instead of
                // `zz_struct_mod.Rectangle` (illegal in C).
                preamble.push_str(&format!("}} zz_struct_{};\n\n", mangle(name)));
                if loc.is_some() {
                    super::push_generated_line(preamble);
                }
                emitted.insert(name.to_string());
            }
        }

        // Sorted roots: HashMap iteration order is randomized per process, so
        // an unsorted walk makes the emitted preamble (and therefore every
        // unit's object-cache key) differ between runs — uncacheable builds.
        let mut names: Vec<String> = self.tp.structs.keys().cloned().collect();
        names.sort();
        for name in &names {
            if self.is_unboxed_struct(name) {
                emit_struct(
                    name,
                    &self.tp,
                    &|n| self.is_unboxed_struct(n),
                    &locs,
                    &mut emitted,
                    &mut preamble,
                );
            }
        }

        preamble
    }

    /// Generate C typedefs for every variable-mode enum (`enum Name.. {..}`).
    ///
    /// Each becomes a flat tagged-union struct:
    ///
    /// ```c
    /// enum { ZZ_ENUM_Shape_Circle = 0, ZZ_ENUM_Shape_Square = 1, ... };
    /// typedef struct {
    ///     int64_t tag;
    ///     union {
    ///         int64_t circle_v;           // Circle(int)
    ///         struct { int64_t w; int64_t h; } square_v;  // Square(int, int)
    ///         int64_t nil_v;              // Nil (no payload)
    ///     } payload;
    /// } zz_enum_mod__Shape;
    /// ```
    ///
    /// Fixed-mode enums stay boxed (`ObjectValue`) and are not emitted here.
    /// Emitted once per reachable variable enum, in sorted order for stable
    /// output across runs.
    pub(crate) fn lower_variable_enums_preamble(&self) -> String {
        let mut names: Vec<String> = self
            .tp
            .enums
            .keys()
            .filter(|n| self.is_variable_enum(n))
            .cloned()
            .collect();
        names.sort();
        if names.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        out.push_str("// ---- variable-mode enum typedefs (tag + active payload only) ----\n");
        let locs: std::collections::HashMap<String, zz_hir::SourceLoc> = self
            .tp
            .stmts()
            .iter()
            .filter_map(|s| match s {
                Stmt::Enum { name, node_id, .. } => self
                    .tp
                    .source_locations
                    .get(node_id)
                    .map(|loc| (name.join("."), loc.clone())),
                _ => None,
            })
            .collect();
        for name in &names {
            let Some(sig) = self.tp.enums.get(name) else {
                continue;
            };
            let loc = locs.get(name);
            if let Some(loc) = loc {
                super::push_line_directive(&mut out, loc);
            }
            let c_type = self.enum_c_type(name);
            // Tag constants, one per variant in declaration order.
            out.push_str("    enum {\n");
            for (i, (vname, _)) in sig.variants.iter().enumerate() {
                let comma = if i + 1 < sig.variants.len() { "," } else { "" };
                out.push_str(&format!(
                    "        {} = {}{}\n",
                    self.enum_tag_const(name, vname),
                    i,
                    comma
                ));
            }
            out.push_str("    };\n\n");
            // Tagged-union struct: tag + payload union sized to the variants.
            out.push_str("    typedef struct {\n");
            out.push_str("        int64_t tag;\n");
            out.push_str("        union {\n");
            for (vname, payload) in &sig.variants {
                let member = format!("{}_v", vname);
                let c_type = match payload {
                    None => "int64_t".to_string(),
                    Some(ty) => self.variant_payload_ctype(ty),
                };
                out.push_str(&format!("            {} {};\n", c_type, member));
            }
            out.push_str("        } payload;\n");
            out.push_str(&format!("    }} {};\n\n", c_type));
            if loc.is_some() {
                super::push_generated_line(&mut out);
            }
        }
        out
    }

    /// C type for a single variant payload, used inside a variable enum's
    /// payload union. Scalar/enum/struct payloads stay inline where
    /// possible; anything else is a boxed `zz_value`.
    fn variant_payload_ctype(&self, ty: &zz_checker::Type) -> String {
        match ty {
            zz_checker::Type::Int => "int64_t".to_string(),
            zz_checker::Type::Float => "double".to_string(),
            zz_checker::Type::Bool => "bool".to_string(),
            zz_checker::Type::Struct(n, _) if self.is_unboxed_struct(n) => {
                format!("zz_struct_{}", mangle(n))
            }
            zz_checker::Type::Struct(..) => "zz_value".to_string(),
            zz_checker::Type::Enum(n, _) if self.is_variable_enum(n) => self.enum_c_type(n),
            zz_checker::Type::Enum(..) => "zz_value".to_string(),
            zz_checker::Type::Tuple(ts) => {
                // Anonymous struct for multi-field payloads.
                let fields: Vec<String> = ts
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let c = match t {
                            zz_checker::Type::Int => "int64_t".to_string(),
                            zz_checker::Type::Float => "double".to_string(),
                            zz_checker::Type::Bool => "bool".to_string(),
                            zz_checker::Type::Struct(n, _) if self.is_unboxed_struct(n) => {
                                format!("zz_struct_{}", mangle(n))
                            }
                            zz_checker::Type::Struct(..) => "zz_value".to_string(),
                            zz_checker::Type::Enum(n, _) if self.is_variable_enum(n) => {
                                self.enum_c_type(n)
                            }
                            _ => "zz_value".to_string(),
                        };
                        format!("{} f{}", c, i)
                    })
                    .collect();
                format!("struct {{ {} }}", fields.join("; "))
            }
            _ => "zz_value".to_string(),
        }
    }

    /// Generate auto `debug_string` functions for every reachable struct:
    /// `zz_struct_debug_<mangled>(const zz_struct_<mangled> *self)` renders
    /// the VM-identical `Type{field: value, ...}` form (embedded fields
    /// recurse into their own debug function; boxed members go through the
    /// runtime string cast, which formats boxed structs the same way).
    /// Only unboxed structs need generated functions — boxed structs are
    /// formatted generically by the C runtime from their field table.
    /// Unused functions carry `__attribute__((unused))` so structs that are
    /// never printed do not warn.
    pub(crate) fn lower_struct_debug_fns(&self) -> String {
        let mut names: Vec<String> = self
            .tp
            .structs
            .keys()
            .filter(|n| self.is_unboxed_struct(n))
            .cloned()
            .collect();
        names.sort();
        let mut out = String::new();
        if names.is_empty() {
            return out;
        }
        out.push_str("// ---- struct debug_string functions (VM-identical display) ----\n");
        // Forward declarations first so any debug fn can call another
        // (e.g. struct A's debug fn calls zz_struct_debug_B for an embedded
        // struct B field) regardless of alphabetical emission order.
        for name in &names {
            let m = mangle(name);
            out.push_str(&format!(
                "__attribute__((unused)) static zz_value zz_struct_debug_{m}(const zz_struct_{m} *self);\n"
            ));
        }
        out.push('\n');
        for name in &names {
            let Some(sig) = self.tp.structs.get(name) else {
                continue;
            };
            let c_type = format!("zz_struct_{}", mangle(name));
            out.push_str(&format!(
                "__attribute__((unused)) static zz_value zz_struct_debug_{m}(const {c_type} *self) {{\n",
                m = mangle(name),
            ));
            out.push_str("    int _e = 0;\n");
            // Bare display name (`user.User` → `User`), matching the VM:
            // identity stays qualified, only printing shortens.
            let display = name.rsplit('.').next().unwrap_or(name);
            out.push_str(&format!(
                "    zz_value _r = zz_str_static(\"{name}{{\");\n",
                name = Self::c_escape_debug(display),
            ));
            for (i, (fname, fty)) in sig.fields.iter().enumerate() {
                if i > 0 {
                    out.push_str("    _r = zz_binop_cat(_r, zz_str_static(\", \"));\n");
                }
                out.push_str(&format!(
                    "    _r = zz_binop_cat(_r, zz_str_static(\"{fname}: \"));\n",
                    fname = Self::c_escape_debug(fname),
                ));
                let val_str = match fty {
                    zz_checker::Type::Int => format!("zz_str_cast(zz_int(self->{fname}), &_e)"),
                    zz_checker::Type::Float => {
                        format!("zz_str_cast(zz_float(self->{fname}), &_e)")
                    }
                    zz_checker::Type::Bool => {
                        format!("zz_str_cast(zz_bool(self->{fname}), &_e)")
                    }
                    zz_checker::Type::Struct(inner, _) if self.is_unboxed_struct(inner) => {
                        format!("zz_struct_debug_{m}(&self->{fname})", m = mangle(inner),)
                    }
                    // Boxed members (strings, boxed structs, arrays, ...):
                    // the runtime string cast formats them VM-identically.
                    _ => format!("zz_str_cast(self->{fname}, &_e)"),
                };
                out.push_str(&format!("    _r = zz_binop_cat(_r, {val_str});\n"));
            }
            out.push_str("    _r = zz_binop_cat(_r, zz_str_static(\"}\"));\n");
            out.push_str("    return _r;\n}\n\n");
        }
        out
    }

    /// Escape a struct/field name for embedding in a C string literal.
    fn c_escape_debug(s: &str) -> String {
        let mut o = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                c => o.push(c),
            }
        }
        o
    }

    /// Find a function's parameter definitions in the AST by name.
    pub(crate) fn find_func_def(&self, name: &str) -> Option<&[Param]> {
        for stmt in &self.tp.program.stmts {
            if let Stmt::Func {
                name: func_name,
                params,
                ..
            } = stmt
            {
                if func_name.join(".") == name {
                    return Some(params);
                }
            }
            // Impl methods: the AST stores `method` inside `impl Type`, while
            // `tp.funcs` keys them as `Type.method`.
            if let Stmt::Impl {
                name: iname,
                methods,
                ..
            } = stmt
            {
                for m in methods {
                    if let Stmt::Func {
                        name: mname,
                        params,
                        ..
                    } = m
                    {
                        let short = mname.join(".");
                        let qualified = format!("{}.{short}", iname.join("."));
                        if qualified == name || short == name {
                            return Some(params);
                        }
                    }
                }
            }
        }
        None
    }

    /// Emit a monomorphized version of a generic function with concrete
    /// scalar type arguments. The function body is lowered with type
    /// variables replaced by concrete types, producing raw C code that
    /// operates directly on `int64_t`/`double`/`bool` values without
    /// `zz_value` boxing.
    ///
    /// Returns `Some(C source)` on success, `None` if the function cannot
    /// be monomorphized (e.g. return type is not scalar).
    pub(crate) fn emit_monomorphized_function(
        &self,
        fname: &str,
        concrete_tys: &[zz_checker::Type],
    ) -> Option<String> {
        let (params, body) = self.find_body(fname)?;
        let sig = self.tp.funcs.get(fname)?;

        // Build substitution: Named(generic_name) → concrete type.
        let sub_map: Vec<(String, zz_checker::Type)> = sig
            .generics
            .iter()
            .zip(concrete_tys.iter())
            .map(|(name, ty)| (name.clone(), ty.clone()))
            .collect();

        // Substitute in param types and return type.
        let substituted_ret = substitute_type(&sig.ret, &sub_map);

        // All params and return must be scalar. Use concrete_tys (the actual
        // call-site types) for param types so the definition signature matches
        // the forward declaration exactly. For genuinely generic functions
        // this equals the substituted types; for functions registered as
        // generic but defined with concrete types (e.g. math.root), it uses
        // the call-site types and the body coerces as needed.
        let mut ptypes: Vec<&'static str> = Vec::with_capacity(concrete_tys.len());
        for t in concrete_tys {
            ptypes.push(Self::scalar_ctype(t)?);
        }
        let ret_c = Self::scalar_ctype(&substituted_ret)?;

        let cname = format!("zz_fn_{}", mangle(fname));
        let mono_name = format!(
            "{}_T_{}",
            cname,
            concrete_tys
                .iter()
                .map(|t| type_name_short(t))
                .collect::<Vec<_>>()
                .join("_")
        );

        let mut o = String::new();
        let pdecls: Vec<String> = ptypes
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{t} __p{i}"))
            .collect();
        let psig = if pdecls.is_empty() {
            "void".to_string()
        } else {
            pdecls.join(", ")
        };
        o.push_str(&format!("static {ret_c} {mono_name}({psig}) {{\n",));
        o.push_str("    zz_arena _func_arena __attribute__((cleanup(zz_arena_destroy)));\n");
        o.push_str("    zz_arena_init(&_func_arena, 65536);\n");
        let mut names = NameCtx::new();
        names.in_monomorphized_body = true;
        names.current_scope = fname.to_string();
        self.seed_globals(&mut names);
        self.seed_scalar_fns(&mut names);
        {
            let param_names: Vec<String> = params.iter().map(|p| p.name.name.clone()).collect();
            names.capture_set = self.body_capture_set(&param_names, body);
        }
        for (i, p) in params.iter().enumerate() {
            let ctype = ptypes[i];
            let pt = &concrete_tys[i];
            names.checker_types.insert(p.name.name.clone(), pt.clone());
            let cid = names.enter_with_type(&p.name.name, ctype);
            o.push_str(&format!("    {ctype} {cid} = __p{i};\n"));
        }
        let zero = match ret_c {
            "double" => "0.0",
            "bool" => "false",
            _ => "0",
        };
        *self.unboxed_ret.borrow_mut() = Some(ret_c);
        self.emit_body_tail(body, &mut names, &mut o, zero);
        *self.unboxed_ret.borrow_mut() = None;
        names.in_monomorphized_body = false;
        Some(o)
    }
}

/// Short type name for monomorphized function mangling.
fn type_name_short(ty: &zz_checker::Type) -> &'static str {
    match ty {
        zz_checker::Type::Int => "int",
        zz_checker::Type::Float => "float",
        zz_checker::Type::Bool => "bool",
        _ => "unknown",
    }
}

/// Substitute type variables in a type according to a substitution map.
fn substitute_type(ty: &zz_checker::Type, sub: &[(String, zz_checker::Type)]) -> zz_checker::Type {
    let sub_map: std::collections::HashMap<&str, &zz_checker::Type> =
        sub.iter().map(|(name, ty)| (name.as_str(), ty)).collect();
    substitute_type_rec(ty, &sub_map)
}

fn substitute_type_rec(
    ty: &zz_checker::Type,
    sub: &std::collections::HashMap<&str, &zz_checker::Type>,
) -> zz_checker::Type {
    match ty {
        zz_checker::Type::Named(name) => {
            if let Some(replacement) = sub.get(name.as_str()) {
                (*replacement).clone()
            } else {
                ty.clone()
            }
        }
        zz_checker::Type::Array(inner) => {
            zz_checker::Type::Array(Box::new(substitute_type_rec(inner, sub)))
        }
        zz_checker::Type::Option(inner) => {
            zz_checker::Type::Option(Box::new(substitute_type_rec(inner, sub)))
        }
        zz_checker::Type::Result(ok, err) => zz_checker::Type::Result(
            Box::new(substitute_type_rec(ok, sub)),
            Box::new(substitute_type_rec(err, sub)),
        ),
        zz_checker::Type::Struct(name, args) => zz_checker::Type::Struct(
            name.clone(),
            args.iter().map(|t| substitute_type_rec(t, sub)).collect(),
        ),
        zz_checker::Type::Enum(name, args) => zz_checker::Type::Enum(
            name.clone(),
            args.iter().map(|t| substitute_type_rec(t, sub)).collect(),
        ),
        zz_checker::Type::Dict(k, v) => zz_checker::Type::Dict(
            Box::new(substitute_type_rec(k, sub)),
            Box::new(substitute_type_rec(v, sub)),
        ),
        zz_checker::Type::Range(inner) => {
            zz_checker::Type::Range(Box::new(substitute_type_rec(inner, sub)))
        }
        other => other.clone(),
    }
}
