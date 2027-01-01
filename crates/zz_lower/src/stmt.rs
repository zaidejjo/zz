//! Statement lowering: let bindings, assignments, if/else, match, loops,
//! returns, and defer.

use std::collections::HashMap;

use zz_frontend::ast::{Block, Expr, FmtPart, Pattern, Stmt, Ty, TyKind};
use zz_frontend::visitor::{AstVisitor, VisitControl};

use super::*;
use crate::expr::mentions_ident;

impl Lowerer {
    /// Lower a `return` value for the current function. Boxed-return
    /// functions wrap scalar operands, and an unboxed struct value becomes
    /// a runtime object: an impl method returning `Box{...}` must not hand
    /// a raw `zz_struct_Box` back to a `zz_value` prototype.
    fn return_value(&self, v: &Expr, names: &mut NameCtx, out: &mut String) -> String {
        if let Some(expected) = *self.unboxed_ret.borrow() {
            let val = self.emit_expr(v, names, out);
            return self.unbox_for_return(v, val, names, expected);
        }
        // Same boxing contract as an implicit tail: unboxed struct values
        // (literals, `self`, fields) must become runtime objects before
        // crossing a `zz_value` return slot. `ty_at` misses expressions
        // whose span has no recorded type and would leak a raw C struct.
        let val = self.emit_tail_value(v, names, out);
        // Clone so the returned value owns its own share: the expression may
        // be a cleanup(zz_release) temporary (e.g. _mresult from a match, or
        // any tail local) whose cleanup would otherwise free the only share
        // before the caller receives it, dangling the return value. zz_clone
        // is a no-op for scalars and interned strings, so this only costs a
        // refcount bump for heap values.
        format!("zz_clone({val})")
    }

    /// Root binding of a store target chain (`m` in `m[i][j]`, `s` in
    /// `s[i].v`, base of a path). Stores invalidate its SROA forwarding
    /// (plus dependents) — an element write may change any element.
    fn store_root_ident(obj: &Expr) -> Option<&str> {
        match obj {
            Expr::Ident { name, .. } => Some(name),
            Expr::Index { obj, .. } | Expr::Field { obj, .. } => Self::store_root_ident(obj),
            Expr::Path { parts, .. } => parts.first().map(String::as_str),
            _ => None,
        }
    }

    /// Addressable container home for an index store: a C lvalue holding
    /// the container, so `zz_index_set` can detach-and-reseat in place.
    /// Plain locals / module vars qualify; struct-field spellings and
    /// computed bases need the temp + write-back triple instead.
    fn index_store_home(&self, obj: &Expr, names: &NameCtx) -> Option<String> {
        match obj {
            Expr::Ident { name, .. } => names.lookup(name).map(str::to_string),
            Expr::Path { parts, .. } => {
                let joined = parts.join(".");
                match names.lookup(&joined) {
                    Some(cid)
                        if !matches!(
                            names.checker_types.get(&parts[0]),
                            Some(zz_checker::Type::Struct(_, _))
                        ) =>
                    {
                        Some(cid.to_string())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Direct home that can be *taken* for the duration of a nested element
    /// store: [`Self::index_store_home`], minus `state` bindings (their
    /// reads/writes take a lock this window does not hold).
    fn take_store_home(&self, obj: &Expr, names: &NameCtx) -> Option<String> {
        let src = match obj {
            Expr::Ident { name, .. } => name.clone(),
            Expr::Path { parts, .. } => parts.join("."),
            _ => return None,
        };
        if self.state_set.contains(&src) {
            return None;
        }
        self.index_store_home(obj, names)
    }

    /// Write an owned container temp back into an assign-target home.
    /// Consumes `tmp` on every path. Homes: direct bindings assign;
    /// Index/Field homes recurse (necessarily cloning the base — the
    /// temp triple always owns its shares, so assign+release balances
    /// without alias analysis); anything else releases (temp-drop,
    /// matching the VM).
    fn emit_store_writeback(
        &self,
        target: &Expr,
        tmp: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) {
        // `state` home (`arr[i] = v`, field stores on a computed state
        // receiver): store the owned temp under the state lock. `zz_assign`
        // retains the new value and releases the old slot; the temp's own
        // share is then dropped, leaving the slot as sole owner.
        if let Some((cid, _flag)) = self.state_target_ids(target) {
            let name = match target {
                Expr::Ident { name, .. } => name.clone(),
                Expr::Path { parts, .. } => parts.join("."),
                _ => String::new(),
            };
            out.push_str(&format!(
                "    zz_state_write_lock(\"{name}\");\n    zz_assign(&{cid}, {tmp});\n    zz_release(&{tmp});\n    zz_state_write_unlock(\"{name}\");\n"
            ));
            return;
        }
        match target {
            Expr::Ident { name, .. } => {
                if let Some(cid) = names.lookup(name).map(str::to_string) {
                    out.push_str(&format!("    zz_assign(&{cid}, {tmp});\n"));
                }
                out.push_str(&format!("    zz_release(&{tmp});\n"));
            }
            Expr::Path { parts, .. } => {
                let joined = parts.join(".");
                let base_is_struct = parts.len() >= 2
                    && matches!(
                        names.checker_types.get(&parts[0]),
                        Some(zz_checker::Type::Struct(_, _))
                    );
                match names.lookup(&joined) {
                    // Direct binding (module vars, promoted slots):
                    // store straight through, unless it spells a
                    // struct-field walk (handled by the peel below).
                    Some(cid) if !base_is_struct => {
                        let cid = cid.to_string();
                        out.push_str(&format!("    zz_assign(&{cid}, {tmp});\n"));
                        out.push_str(&format!("    zz_release(&{tmp});\n"));
                    }
                    _ if base_is_struct => {
                        // Struct-field home: peel the last segment into a
                        // field store on the parent prefix, then recurse.
                        // The prefix is strictly shorter, so this ends at
                        // a direct home (or a drop) above.
                        let prefix = Expr::Path {
                            parts: parts[..parts.len() - 1].to_vec(),
                            span: zz_frontend::span::Span { start: 0, end: 0 },
                            node_id: zz_frontend::ast::NodeId::default(),
                        };
                        let leaf = parts.last().cloned().unwrap_or_default();
                        let tmp_p = names.fresh("_wbpp");
                        let emitted_prefix = self.emit_expr(&prefix, names, out);
                        out.push_str(&format!("    zz_value {tmp_p} = {emitted_prefix};\n"));
                        out.push_str(&format!(
                            "    zz_object_set_field(&{tmp_p}, \"{leaf}\", {tmp});\n"
                        ));
                        out.push_str(&format!("    zz_release(&{tmp});\n"));
                        self.emit_store_writeback(&prefix, &tmp_p, names, out);
                    }
                    _ => {
                        out.push_str(&format!("    zz_release(&{tmp});\n"));
                    }
                }
            }
            Expr::Index {
                obj, index, span, ..
            } => {
                // Direct home: take the container out of its slot so
                // `zz_index_set` sees `refs == 1` and mutates in place.
                // The clone-and-write-back triple used to leave refs >= 2,
                // so every element write deep-copied the whole container —
                // filling an array/dict of containers (`a[i].f = v`,
                // `m[i][j] = v`) was O(n^2).
                if let Some(cid) = self.take_store_home(obj, names) {
                    let idx_raw = self.emit_expr(index, names, out);
                    let idx_boxed = self.box_index_arg(index, idx_raw, names);
                    let base_tmp = names.fresh("_wbb");
                    let e = names.fresh("_wbe");
                    let itrap = names.fresh("_wbi");
                    let func = names.current_scope.clone();
                    out.push_str(&format!("    zz_value {base_tmp} = {cid};\n"));
                    out.push_str(&format!("    {cid} = zz_unit();\n"));
                    out.push_str(&format!("    zz_value {itrap} = {idx_boxed};\n"));
                    out.push_str(&format!("    int {e} = 0;\n"));
                    out.push_str(&format!(
                        "    zz_index_set(&{base_tmp}, {itrap}, {tmp}, &{e});\n"
                    ));
                    out.push_str(&format!(
                        "    if ({e}) {{ zz_index_trap({base_tmp}, {itrap}, \"{func}\"); }}\n"
                    ));
                    out.push_str(&format!("    {cid} = {base_tmp};\n"));
                    return;
                }
                // Nested index home: clone `obj` (e.g. `m[0]` → `[1,2]`),
                // set `clone[index] = tmp` (the fully-modified inner value,
                // e.g. `99`), then write the base back through `obj`. Recursion
                // bottoms at a direct Ident/Path home, so `m[0][1] = 99`
                // becomes: clone `m[0]` → `[1,2]`; `clone[1] = 99` → `[1,99]`;
                // write `[1,99]` back through `m[0]` into `m`. `tmp` already
                // holds the complete modified inner value.
                let base = self.emit_expr(obj, names, out);
                let idx_raw = self.emit_expr(index, names, out);
                let idx_boxed = self.box_index_arg(index, idx_raw, names);
                let base_tmp = names.fresh("_wbb");
                let e = names.fresh("_wbe");
                let itrap = names.fresh("_wbi");
                let func = names.current_scope.clone();
                out.push_str(&format!("    zz_value {base_tmp} = zz_clone({base});\n"));
                out.push_str(&format!("    zz_value {itrap} = {idx_boxed};\n"));
                out.push_str(&format!("    int {e} = 0;\n"));
                out.push_str(&format!(
                    "    zz_index_set(&{base_tmp}, {itrap}, {tmp}, &{e});\n"
                ));
                out.push_str(&format!(
                    "    if ({e}) {{ zz_index_trap({base_tmp}, {itrap}, \"{func}\"); }}\n"
                ));
                let _ = span;
                self.emit_store_writeback(obj, &base_tmp, names, out);
            }
            Expr::Field { obj, name, .. } => {
                // Field home: store into an owned copy of the receiver,
                // then write the receiver back (set_field detaches shared
                // headers internally).
                let recv = self.emit_expr(obj, names, out);
                let recv_tmp = names.fresh("_wbr");
                out.push_str(&format!("    zz_value {recv_tmp} = zz_clone({recv});\n"));
                out.push_str(&format!(
                    "    zz_object_set_field(&{recv_tmp}, \"{name}\", {tmp});\n"
                ));
                out.push_str(&format!("    zz_release(&{tmp});\n"));
                self.emit_store_writeback(obj, &recv_tmp, names, out);
            }
            _ => {
                out.push_str(&format!("    zz_release(&{tmp});\n"));
            }
        }
    }

    /// True when `e` is a call to a reachable native whose VM counterpart
    /// *raises* `EvalError` on failure (rather than returning a storable
    /// `Result(Err)` value, like `json.deep_get`/`json.parse`). For raising
    /// natives a statement-position call must propagate `Err`: abort with
    /// `zz_native_err_abort`. Non-raising natives return a `Result` value
    /// that the VM stores, so they must NOT abort here.
    pub(crate) fn callee_raises(&self, e: &Expr) -> bool {
        use zz_frontend::ast::Expr as E;
        let (joined, head) = match e {
            E::Call { callee, .. } => match callee.as_ref() {
                E::Ident { name, .. } => {
                    return self.reachable_natives.contains(name) && Self::raising_native(name);
                }
                E::Path { parts, .. } if !parts.is_empty() => (parts.join("."), parts[0].as_str()),
                E::Field { obj, name, .. } if matches!(obj.as_ref(), E::Ident { .. }) => {
                    let obj_name = match obj.as_ref() {
                        E::Ident { name, .. } => name.as_str(),
                        _ => unreachable!(),
                    };
                    (format!("{obj_name}.{name}"), obj_name)
                }
                _ => return false,
            },
            _ => return false,
        };
        let canonical = self
            .import_ns_aliases
            .get(head)
            .map(|ns| format!("{ns}.{}", &joined[joined.find('.').unwrap_or(0) + 1..]))
            .unwrap_or_else(|| joined.clone());
        (self.reachable_natives.contains(&canonical) || self.reachable_natives.contains(&joined))
            && (Self::raising_native(&canonical) || Self::raising_native(&joined))
    }

    /// Natives whose VM implementation returns `Err(EvalError)` (raises) on
    /// failure instead of wrapping the error as `Ok(Result(Err))`. Only these
    /// abort on a statement-position `Err`; Result-returning natives store
    /// the value and are handled by `match`/`?`.
    fn raising_native(name: &str) -> bool {
        matches!(
            name,
            "std.http.listen_tls"
                | "std.http.listen_tls_cfg"
                | "http.listen_tls"
                | "http.listen_tls_cfg"
                | "std.sqlz.mysql.connect"
                | "sqlz.mysql.connect"
        )
    }

    /// Emit `zz_state_global_unlock()` once per enclosing `atomic { }` block, for
    /// use before a `return` that escapes an `atomic { }` body (whose
    /// post-body unlock is unreachable). `atomic { }` only locks when
    /// `needs_state_lock()`, so `atomic_depth > 0` implies the lock is held.
    /// Resets `atomic_depth` to zero because `return` unwinds every enclosing
    /// atomic block and exits the function.
    fn emit_atomic_unlocks(&self, out: &mut String) {
        let n = self.atomic_depth.get() as usize;
        if n > 0 {
            out.push_str(&"    zz_state_global_unlock();\n".repeat(n));
            self.atomic_depth.set(0);
        }
    }

    /// Emit one statement, bracketing it with `#line` directives when the
    /// statement has a user source location.
    pub(crate) fn emit_stmt(
        &self,
        stmt: &Stmt,
        names: &mut NameCtx,
        out: &mut String,
        is_tail: bool,
    ) {
        let loc = self.tp.source_locations.get(&stmt.node_id());
        if let Some(loc) = loc {
            super::push_line_directive(out, loc);
        }
        self.emit_stmt_inner(stmt, names, out, is_tail);
        if loc.is_some() {
            super::push_generated_line(out);
        }
    }

    fn emit_stmt_inner(&self, stmt: &Stmt, names: &mut NameCtx, out: &mut String, is_tail: bool) {
        match stmt {
            Stmt::Decl {
                ty, name, value, ..
            } => {
                // Track zero-initialized loop induction variables for
                // while-loop pointer-arithmetic emission: `k := 0` before
                // `while k < len(arr)` means `k` starts at 0, so
                // `T *ptr = arr;` is safe. Entries are cleared at the end
                // of each loop to avoid stale entries leaking across loops.
                if matches!(value, Expr::Int { value: 0, .. }) {
                    self.zero_init_loop_vars
                        .borrow_mut()
                        .insert(name.name.clone());
                }
                // Look up the type of the initializer expression.
                // `ty_at` may return `None` for compound expressions
                // (BinOp) that the checker doesn't type directly; fall
                // back to the left operand's declared type so that
                // `total := total + arr[i]` gets `int64_t` instead of
                // `zz_value`, enabling the redeclaration-as-assignment
                // fast path below.
                let checker_ty = self.ty_at(names, value.span());
                let ctype: String = checker_ty
                    .as_ref()
                    .map(|t| self.type_to_c(t))
                    .unwrap_or_else(|| {
                        names
                            .lookup_type(&name.name)
                            .unwrap_or("zz_value")
                            .to_string()
                    });
                let db_local = matches!(&checker_ty, Some(zz_checker::Type::Db));
                // Store the checker type for method dispatch (e.g., to distinguish
                // str.contains from vec.contains when the receiver is a local).
                if let Some(ct) = checker_ty {
                    names.checker_types.insert(name.name.clone(), ct.clone());
                }

                // ---- Flat arrays of unboxed structs ---------------------------
                // `arr: [Pt] = []` where Pt is all-scalar lowers to a contiguous
                // C buffer (`zz_struct_Pt *arr` + `arr_len` + `arr_cap`) instead
                // of a boxed `zz_value` container. Element reads/writes, length,
                // and field access then become direct C operations — this is the
                // struct_access hot path. Untyped `arr := []` keeps `ty == None`
                // and stays boxed (zz_value), so existing code and index-set /
                // index-receiver method receivers are unaffected. Non-empty
                // literals (`[Pt{...}, ...]`) keep boxing for now.
                let flat_struct_name = if !self.green_active()
                    && names.flat_locals.contains(&name.name)
                    && matches!(value, Expr::Array { elems, .. } if elems.is_empty())
                {
                    match &ty {
                        Some(Ty {
                            kind: TyKind::Array(inner),
                            ..
                        }) => match &inner.kind {
                            TyKind::Named(sname, _) if self.is_unboxed_struct(sname) => {
                                Some(sname.clone())
                            }
                            _ => None,
                        },
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(sname) = flat_struct_name {
                    let elem = self.struct_c_type(&sname);
                    let ptr_ty = format!("{elem} *");
                    let cid = names.enter_with_type(&name.name, &ptr_ty);
                    let len_cid = names.enter_with_type(&format!("{}_len", name.name), "int64_t");
                    let cap_cid = names.enter_with_type(&format!("{}_cap", name.name), "int64_t");
                    // Empty literal → NULL buffer; len/cap start at 0, grow via
                    // the inline flat-array push in Expr::Call.
                    out.push_str(&format!("    {ptr_ty} {cid} = NULL;\n"));
                    out.push_str(&format!("    int64_t {len_cid} = 0;\n"));
                    out.push_str(&format!("    int64_t {cap_cid} = 0;\n"));
                    return;
                }
                // ---- Flat arrays of scalars ---------------------------------
                // `arr: [int] = []` where the element type is a scalar lowers to
                // a contiguous C buffer (`int64_t *arr` + `arr_len` + `arr_cap`)
                // instead of a boxed `zz_value` container. This is the array_sum
                // hot path: push becomes a raw store, index becomes a direct
                // `arr[k]` read, and `len(arr)` folds to `arr_len` — no
                // `zz_vec_append`, `zz_index_get`, or `zz_vec_len` runtime calls.
                let flat_scalar_ctype = if !self.green_active()
                    && names.flat_locals.contains(&name.name)
                    && matches!(value, Expr::Array { elems, .. } if elems.is_empty())
                {
                    match &ty {
                        Some(Ty {
                            kind: TyKind::Array(inner),
                            ..
                        }) => match &inner.kind {
                            TyKind::Int => Some("int64_t"),
                            TyKind::Float => Some("double"),
                            TyKind::Bool => Some("bool"),
                            _ => None,
                        },
                        _ => None,
                    }
                } else {
                    None
                };
                if let Some(elem_ctype) = flat_scalar_ctype {
                    let ptr_ty = format!("{elem_ctype} *");
                    let cid = names.enter_with_type(&name.name, &ptr_ty);
                    let len_cid = names.enter_with_type(&format!("{}_len", name.name), "int64_t");
                    let cap_cid = names.enter_with_type(&format!("{}_cap", name.name), "int64_t");
                    // Empty literal → NULL buffer; len/cap start at 0, grow via
                    // the inline flat-array push in Expr::Call.
                    out.push_str(&format!("    {ptr_ty} {cid} = NULL;\n"));
                    out.push_str(&format!("    int64_t {len_cid} = 0;\n"));
                    out.push_str(&format!("    int64_t {cap_cid} = 0;\n"));
                    return;
                }

                // ---- Flat row arrays (unboxed nested arrays) -----------------
                // `a := []` whose every push appends a flat scalar row lowers
                // to `zz_flat_row *`: each element carries a row buffer and
                // its length, so `a[i][j]` reads/stores reach the row data
                // directly. Rows are snapshotted on push (see the push
                // lowering), which keeps the boxed layout's value semantics.
                if !self.green_active()
                    && ty.is_none()
                    && names.flat_rows.contains(&name.name)
                    && matches!(value, Expr::Array { elems, .. } if elems.is_empty())
                {
                    let cid = names.enter_with_type(&name.name, "zz_flat_row *");
                    let len_cid = names.enter_with_type(&format!("{}_len", name.name), "int64_t");
                    let cap_cid = names.enter_with_type(&format!("{}_cap", name.name), "int64_t");
                    out.push_str(&format!("    zz_flat_row * {cid} = NULL;\n"));
                    out.push_str(&format!("    int64_t {len_cid} = 0;\n"));
                    out.push_str(&format!("    int64_t {cap_cid} = 0;\n"));
                    return;
                }

                // ---- Flat arrays from ty: None declarations (inferred from push usage) ----
                // `rows := []` where all `rows.push(...)` are struct literals of the
                // same unboxed struct type (or scalar pushes) lowers to flat storage
                // instead of a boxed zz_value container. `infer_flat_from_push_usage`
                // populated `flat_locals` and `flat_scalar_types` during body prelude.
                if !self.green_active()
                    && names.flat_locals.contains(&name.name)
                    && matches!(value, Expr::Array { elems, .. } if elems.is_empty())
                    && ty.is_none()
                {
                    if let Some(elem_ctype) = names.flat_scalar_types.get(&name.name) {
                        let ptr_ty = format!("{elem_ctype} *");
                        let cid = names.enter_with_type(&name.name, &ptr_ty);
                        let len_cid =
                            names.enter_with_type(&format!("{}_len", name.name), "int64_t");
                        let cap_cid =
                            names.enter_with_type(&format!("{}_cap", name.name), "int64_t");
                        out.push_str(&format!("    {ptr_ty} {cid} = NULL;\n"));
                        out.push_str(&format!("    int64_t {len_cid} = 0;\n"));
                        out.push_str(&format!("    int64_t {cap_cid} = 0;\n"));
                        return;
                    }
                }

                // ---- Fresh dict fast path ----
                // `d := {}` where d is provably fresh and only used for
                // `d[k] = v` inserts and `len(d)` reads lowers to a pre-sized
                // arena dict with direct `entries[]` writes, bypassing
                // `zz_index_set` (no hash probe, no key clone, no tag
                // dispatch). If the dict fills up, the insert path falls
                // back to `zz_index_set`.
                if !self.green_active()
                    && names.fresh_dict_locals.contains(&name.name)
                    && matches!(value, Expr::Dict { entries, .. } if entries.is_empty())
                {
                    let cid = names.enter(&name.name);
                    let len_cid = names.enter_with_type(&format!("{}_len", name.name), "int64_t");
                    let cap_cid = names.enter_with_type(&format!("{}_cap", name.name), "int64_t");
                    // Pre-size with a reasonable hint. Heap dicts grow
                    // automatically; if the dict fills up, the insert path
                    // falls back to zz_index_set.
                    const DICT_HINT: usize = 256;
                    out.push_str(&format!(
                        "    zz_value {cid} = zz_dict_new_sized({hint});\n",
                        hint = DICT_HINT
                    ));
                    out.push_str(&format!("    int64_t {len_cid} = 0;\n"));
                    // Heap dicts start with cap = DICT_HINT; track it so the
                    // fast path can skip zz_index_set when there's room.
                    out.push_str(&format!(
                        "    int64_t {cap_cid} = {hint};\n",
                        hint = DICT_HINT
                    ));
                    return;
                }

                // ---- Flat arrays from list comprehensions ------------------
                // `[true for _ in 0..n]` lowers to flat `bool *` storage with
                // direct index access. The ListComp lowering already emitted
                // the allocation + fill loop and recorded `last_flat_comp`.
                // Here we declare the target variable as a flat local that
                // aliases the comprehension's buffer, so subsequent `flags[k]`
                // reads/writes become raw `buf[k]` access with no boxing,
                // bounds checks, or refcount traffic.
                if !self.green_active() {
                    if let Some((buf_var, elem_ctype)) = names.last_flat_comp.clone() {
                        let ptr_ty = format!("{elem_ctype} *");
                        let cid = names.enter_with_type(&name.name, &ptr_ty);
                        let len_cid =
                            names.enter_with_type(&format!("{}_len", name.name), "int64_t");
                        let cap_cid =
                            names.enter_with_type(&format!("{}_cap", name.name), "int64_t");
                        // Alias the comprehension's buffer directly (no copy).
                        out.push_str(&format!("    {ptr_ty} {cid} = {buf_var};\n"));
                        out.push_str(&format!(
                            "    int64_t {len_cid} = (int64_t){buf_var}_len;\n"
                        ));
                        out.push_str(&format!(
                            "    int64_t {cap_cid} = (int64_t){buf_var}_cap;\n"
                        ));
                        // Register for bounds-check elimination: array length
                        // is the comprehension count, so `flags[k]` with
                        // `k < count` is provably in bounds.
                        if let Some(len_expr) = names.array_len_exprs.get(&buf_var) {
                            names
                                .array_len_exprs
                                .insert(name.name.clone(), len_expr.clone());
                        } else {
                            names
                                .array_len_exprs
                                .insert(name.name.clone(), format!("{buf_var}_cap"));
                        }
                        // Mark as flat local so flat_index_receiver matches.
                        names.flat_locals.insert(name.name.clone());
                        return;
                    }
                }

                // Loop-carried string accumulator hoisting: `s = s + rhs`
                // inside a loop builds a persistent mutable builder before
                // the loop, appends per iteration, and freezes after. Avoids
                // the O(n^2) realloc+copy cascade of zz_binop_cat. Only fires
                // at loop depth 1 so nested-loop bodies never leak code into
                // an enclosing loop's pre/post code.
                if self.loop_depth.get() >= 1 && ctype == "zz_value" {
                    if let Expr::Binary {
                        op: zz_frontend::ast::BinOp::Add,
                        left,
                        right,
                        ..
                    } = value
                    {
                        let left_is_target = match left.as_ref() {
                            Expr::Ident {
                                name: left_name, ..
                            } => left_name == &name.name,
                            Expr::Path { parts, .. } => parts.join(".") == name.name,
                            _ => false,
                        };
                        if left_is_target {
                            let cid = names
                                .lookup(&name.name)
                                .map(str::to_string)
                                .unwrap_or_else(|| name.name.clone());
                            let rhs_text = self.emit_expr(right.as_ref(), names, out);
                            let _already = self
                                .accumulated_names
                                .borrow_mut()
                                .insert(name.name.clone());
                            // Convert the accumulator to an exclusively-owned
                            // mutable builder, preserving any content (an inner
                            // loop may have frozen it back to ZZ_STR). Later
                            // iterations find it mutable and skip the copy.
                            Self::emit_ensure_mutable(out, &cid);
                            out.push_str(&format!(
                                "    zz_str_append_mut_str(&{cid}, {rhs_text});\n"
                            ));
                            // Freeze immediately so any later read this
                            // iteration sees a well-formed immutable string.
                            // The next append retags it mutable in place.
                            out.push_str(&format!("    {cid} = zz_str_freeze({cid});\n"));
                            return;
                        }
                    }
                }

                // Check if this is a struct initialization
                if let Expr::StructInit {
                    name: struct_name, ..
                } = value
                {
                    if self.is_unboxed_struct(struct_name) {
                        let c_type = self.struct_c_type(struct_name);
                        if self.green_active() {
                            self.stmt_direct.set(true);
                        }
                        let val = self.emit_expr(value, names, out);
                        if self.green_active() {
                            let captured = names.capture_set.contains(&name.name);
                            let (ptr, deref, n) = self.green_cell(
                                names,
                                &c_type,
                                captured,
                                out,
                                Some("_green_arena"),
                            );
                            out.push_str(&format!("    {deref} = {val};\n"));
                            names.enter_cell(&name.name, &ptr, &deref, &c_type, n);
                        } else if names.capture_set.contains(&name.name) {
                            // Captured struct: heap cell holding the unboxed value.
                            let n = names.bump_counter();
                            let ptr = format!("_cell{n}");
                            let deref = NameCtx::owner_deref(&ptr);
                            self.emit_cell_alloc(&ptr, &c_type, &val, out);
                            names.enter_cell(&name.name, &ptr, &deref, &c_type, n);
                        } else {
                            let cid = names.enter_with_type(&name.name, &c_type);
                            out.push_str(&format!("    {c_type} {cid} = {val};\n"));
                        }
                        return;
                    }
                }

                // `b := a` where `a` is a struct-typed value: the new
                // binding is a `zz_value`, so box (copy) the source into
                // a runtime object — a raw C struct is not a `zz_value`.
                // Calls already return owned objects and struct literals
                // are handled above, so only plain value paths copy here
                // (this also gives VM-matching value semantics).
                let struct_copy: Option<String> = match value {
                    Expr::Ident { .. } | Expr::Field { .. } | Expr::Path { .. } => {
                        match self.ty_at(names, value.span()) {
                            Some(zz_checker::Type::Struct(s, _)) => Some(s.clone()),
                            _ => None,
                        }
                    }
                    _ => None,
                };

                // Emit the RHS expression FIRST, while the variable name still
                // resolves to the PREVIOUS scope entry (if any). This is critical
                // for redeclarations like `total := total + item` inside loop
                // bodies: the RHS must reference the old `total`, not the new one.
                //
                // In a green closure the RHS may be a statement-level
                // suspendable call: flag it so the call lowerer suspends
                // instead of parking.
                if self.green_active() {
                    self.stmt_direct.set(true);
                }
                // Flat-storage comprehensions are only sound when this Decl
                // consumes the buffer below (`last_flat_comp`). Every other
                // context lowers the comprehension to a boxed `zz_array`, and a
                // nested comprehension inside a larger RHS stays boxed.
                let flat_comp = !self.green_active() && matches!(value, Expr::ListComp { .. });
                let val = match struct_copy {
                    Some(ref sname) => self.emit_boxed_value(sname, value, names, out),
                    None => {
                        self.flat_comp_ok.set(flat_comp);
                        // Pure-region locking is owned by `emit_expr` (R1/R2).
                        let v = self.emit_expr(value, names, out);
                        self.flat_comp_ok.set(false);
                        v
                    }
                };
                // Snapshot the emitted RHS for the array record below
                // (`final_val` moves `val` for boxed types).
                let emitted_val = val.clone();

                // Flat comprehension result: `[true for _ in 0..n]` produced
                // flat `bool *` storage (see ListComp lowering). Declare the
                // target as a flat local aliasing the buffer, so subsequent
                // `flags[k]` reads/writes are raw memory access.
                if !self.green_active() {
                    if let Some((buf_var, elem_ctype)) = names.last_flat_comp.clone() {
                        let ptr_ty = format!("{elem_ctype} *");
                        let cid = names.enter_with_type(&name.name, &ptr_ty);
                        let len_cid =
                            names.enter_with_type(&format!("{}_len", name.name), "int64_t");
                        let cap_cid =
                            names.enter_with_type(&format!("{}_cap", name.name), "int64_t");
                        out.push_str(&format!("    {ptr_ty} {cid} = {buf_var};\n"));
                        out.push_str(&format!(
                            "    int64_t {len_cid} = (int64_t){buf_var}_len;\n"
                        ));
                        out.push_str(&format!(
                            "    int64_t {cap_cid} = (int64_t){buf_var}_cap;\n"
                        ));
                        if let Some(len_expr) = names.array_len_exprs.get(&buf_var) {
                            names
                                .array_len_exprs
                                .insert(name.name.clone(), len_expr.clone());
                        } else {
                            names
                                .array_len_exprs
                                .insert(name.name.clone(), format!("{buf_var}_cap"));
                        }
                        names.flat_locals.insert(name.name.clone());
                        names.last_flat_comp = None; // consumed
                        return;
                    }
                }

                // NOW enter the new scope entry with the correct C type.
                // For scalars, use enter_with_type so that any subsequent code
                // (e.g. the loop body in a for-loop) sees the correct type
                // during scalar_operand_type lookups.
                //
                // For scalar types, extract the underlying value from the zz_value
                // UNLESS the emitted expression is already unboxed (a binary
                // op on unboxed scalars produces a raw int64_t, not a zz_value;
                // a raw scalar variable likewise needs no extraction).
                // Use raw_scalar_text (not emitted_is_raw_scalar) to detect
                // raw scalars: binary expressions like `x * 0.5` emit as
                // `zz_binop(...)` (boxed zz_value) but are genuinely raw
                // scalars under the hood. raw_scalar_text sees through the
                // boxed emission to the actual scalar type.
                let raw_scalar = crate::context::raw_scalar_text(value, &val, names);
                let val_is_unboxed = raw_scalar.is_some();
                let raw_ctype = raw_scalar.as_ref().map(|(_, t)| *t);
                let effective_ctype = raw_ctype.unwrap_or(ctype.as_str());
                // Struct-typed decl from a boxed RHS (e.g. `c := b.inc(41)`):
                // unbox the zz_value into a raw struct variable. Without this
                // we'd emit `zz_struct_Box c = <zz_value>` — a C type error.
                // The Assign path handles this at stmt.rs:1075; Decl needs it too.
                if effective_ctype.starts_with("zz_struct_") && !val_is_unboxed {
                    if let Some(sname) = self.unmangled_struct_name(effective_ctype) {
                        let (raw, cell): (String, Option<(String, String, usize)>) = if self
                            .green_active()
                        {
                            let captured = names.capture_set.contains(&name.name);
                            let (ptr, deref, n) = self.green_cell(
                                names,
                                effective_ctype,
                                captured,
                                out,
                                Some("_green_arena"),
                            );
                            (deref.clone(), Some((ptr, deref, n)))
                        } else if names.capture_set.contains(&name.name) {
                            let n = names.bump_counter();
                            let ptr = format!("_cell{n}");
                            let deref = NameCtx::owner_deref(&ptr);
                            out.push_str(&format!(
                                    "    {effective_ctype} *{ptr} = ({effective_ctype}*)malloc(sizeof({effective_ctype}));\n"
                                ));
                            (deref.clone(), Some((ptr, deref, n)))
                        } else {
                            let cid = names.enter_with_type(&name.name, effective_ctype);
                            out.push_str(&format!("    {effective_ctype} {cid};\n"));
                            (cid, None)
                        };
                        let tmp = names.fresh("_unbox");
                        out.push_str(&format!("    zz_value {tmp} = {val};\n"));
                        self.emit_unbox_struct(&sname, &tmp, &raw, names, out);
                        if let Some((ptr, deref, n)) = cell {
                            names.enter_cell(&name.name, &ptr, &deref, effective_ctype, n);
                        }
                        return;
                    }
                }
                let final_val = match effective_ctype {
                    "int64_t" => {
                        if val_is_unboxed {
                            raw_scalar
                                .as_ref()
                                .map(|(raw, _)| raw.clone())
                                .unwrap_or_else(|| format!("({val}).i"))
                        } else {
                            format!("({val}).i")
                        }
                    }
                    "double" => {
                        if val_is_unboxed {
                            raw_scalar
                                .as_ref()
                                .map(|(raw, _)| raw.clone())
                                .unwrap_or_else(|| format!("zz_val_to_double({val})"))
                        } else {
                            // Unbox a boxed `zz_value` to a C double, coercing an
                            // int argument to float (matching the VM's `to_float`)
                            // so `math.log(1)` (int arg, float param) reads a valid
                            // value instead of uninitialized `.f` memory.
                            format!("zz_val_to_double({val})")
                        }
                    }
                    "bool" => {
                        if val_is_unboxed {
                            raw_scalar
                                .as_ref()
                                .map(|(raw, _)| raw.clone())
                                .unwrap_or_else(|| format!("({val}).b"))
                        } else {
                            format!("({val}).b")
                        }
                    }
                    "zz_value" if val_is_unboxed => {
                        // Raw scalar (e.g. from binary fold or _u call) assigned
                        // to a boxed `zz_value` variable: box the raw text with
                        // the constructor matching its C type.
                        let (raw, t) = raw_scalar.as_ref().unwrap();
                        let ctor = match *t {
                            "double" => "zz_float",
                            "bool" => "zz_bool",
                            _ => "zz_int",
                        };
                        format!("{ctor}({raw})")
                    }
                    _ => val,
                };
                // Constant propagation (Phase 3c): record a literal scalar
                // binding so a later `y := x + 1` folds `x` to its constant
                // value. Invalidate any stale binding when the RHS is not a
                // known constant (a missed fold, never a wrong one).
                if let Some(cv) = const_of(value, names) {
                    names.set_const_val(&name.name, ConstVal { value: cv });
                } else {
                    names.invalidate_const_val(&name.name);
                }
                // Captured bindings become shared heap cells instead of plain
                // locals: the stack entry holds the deref expr so every use
                // site transparently reads/writes the shared cell.
                // Green closures put EVERY binding in a task-frame cell
                // (locals must survive a suspend): same transparency,
                // frame-backed lifetime.
                if self.green_active() {
                    let captured = names.capture_set.contains(&name.name);
                    let (ptr, deref, n) =
                        self.green_cell(names, &ctype, captured, out, Some("_green_arena"));
                    out.push_str(&format!("    {deref} = {final_val};\n"));
                    names.enter_cell(&name.name, &ptr, &deref, &ctype, n);
                } else if names.capture_set.contains(&name.name) {
                    let n = names.bump_counter();
                    let ptr = format!("_cell{n}");
                    let deref = NameCtx::owner_deref(&ptr);
                    self.emit_cell_alloc(&ptr, &ctype, &final_val, out);
                    names.enter_cell(&name.name, &ptr, &deref, &ctype, n);
                } else {
                    // If `name` already exists in the local scope (stack) with
                    // the same C type, this is a redeclaration like
                    // `total := total + item` inside a loop body. Emit an
                    // assignment to the existing variable instead of
                    // shadowing it with a fresh local that is immediately
                    // discarded. The RHS was already emitted above while
                    // `name` still resolved to the old entry, so it
                    // correctly reads the old value.
                    //
                    // Names only in `names.globals` (module globals not yet
                    // declared in this scope) are not redeclarations — keep
                    // the declaration so the global gets its C declaration.
                    // If the C type changed (e.g. int64_t -> zz_value), also
                    // keep the declaration: assigning across types is a
                    // miscompile. Finally, a binding that lives only in an
                    // outer scope must be shadowed by a fresh local (matching
                    // the VM's block scoping), not reassigned: only a binding
                    // in the *current* scope is a redeclaration.
                    let is_redecl = names.lookup(&name.name).is_some()
                        && names.lookup_type(&name.name) == Some(effective_ctype)
                        && names.is_in_current_scope(&name.name);
                    if is_redecl {
                        // `is_redecl` (above) guarantees `lookup` is Some;
                        // `unwrap_or` avoids a panic on the unreachable path.
                        let cid = names.lookup(&name.name).unwrap_or("");
                        out.push_str(&format!("    {cid} = {final_val};\n"));
                    } else {
                        let cid = if matches!(effective_ctype, "int64_t" | "double" | "bool") {
                            names.enter_with_type(&name.name, effective_ctype)
                        } else {
                            names.enter(&name.name)
                        };
                        // Update the name ctx with the correct type (covers non-scalar
                        // types and any type not yet set).
                        if let Some(vec) = names.stack.get_mut(&name.name) {
                            if let Some((_, existing_ty)) = vec.last_mut() {
                                *existing_ty = effective_ctype.to_string();
                            }
                        }
                        // Function-scope locals (declared outside any
                        // loop) have no other release site: `loop_scope_end`
                        // only covers bindings created inside a loop, and a
                        // C local dying at function return does not run
                        // `zz_release`. Attach a cleanup attribute so heap
                        // arrays/strings/dicts die on every exit path,
                        // including early `return`/`?`. DB handles use the
                        // same idempotent release (it nulls the slot), so
                        // they need no special attribute.
                        //
                        // Loop-body locals are deliberately excluded:
                        // `loop_scope_end` already releases them each
                        // iteration, and `zz_release` does not clear the
                        // slot for non-DB tags — a second cleanup would
                        // double-free.
                        let cleanup_attr =
                            if self.loop_scope_depth.get() == 0 && effective_ctype == "zz_value" {
                                " __attribute__((cleanup(zz_release)))"
                            } else if db_local {
                                " __attribute__((cleanup(zz_db_value_cleanup)))"
                            } else {
                                ""
                            };
                        out.push_str(&format!(
                            "    {effective_ctype} {cid}{cleanup_attr} = {final_val};\n"
                        ));
                    }
                }
                // Track array literals so `len(v)` can fold to the arity,
                // and record pure-scalar literals for index forwarding
                // (`arr[lit]` reads lower to the element's raw C expr).
                // Any other RHS drops a shadowed literal binding; an
                // Ident RHS aliases it (the new binding may mutate the
                // shared buffer, so the source's forwarding dies too).
                if let Expr::Array { elems, .. } = value {
                    names.set_array_len(&name.name, elems.len());
                    self.record_array_elems(&name.name, elems, &emitted_val, names);
                } else if let Expr::Dict { entries, .. } = value {
                    names.set_dict_len(&name.name, entries.len());
                } else if let Expr::ListComp { iter, .. } = value {
                    // List comprehension `[x for _ in 0..n]` produces an array
                    // of length `n`. Record it so bounds-check elimination can
                    // prove `flags[k]` is in bounds when `k < n`.
                    if let Some((_, end_expr)) = match iter.as_ref() {
                        Expr::Call { callee, args, .. } => {
                            let is_range = matches!(
                                callee.as_ref(),
                                Expr::Ident { name, .. } if name == "range"
                            );
                            if is_range && args.len() == 2 {
                                Some((args[0].clone(), args[1].clone()))
                            } else {
                                None
                            }
                        }
                        Expr::Range { start, end, .. } => {
                            Some((start.as_ref().clone(), end.as_ref().clone()))
                        }
                        _ => None,
                    } {
                        let b = self.emit_expr(&end_expr, names, &mut String::new());
                        names.array_len_exprs.insert(name.name.clone(), b);
                    }
                    names.invalidate_stack_array_elems(&name.name);
                } else {
                    names.invalidate_stack_array_elems(&name.name);
                    if let Expr::Ident { name: src, .. } = value {
                        if names.stack_array_elems.contains_key(src) {
                            names.invalidate_stack_array_elems(src);
                        }
                    }
                }
                // Non-negative flow fact for the binding just entered (see
                // `NameCtx::nonneg`). Recorded here, after the C id exists, so
                // the fact attaches to this binding and never to a shadowed
                // one; the early-returning layouts above (flat arrays/rows,
                // structs, comprehensions) do not hold index values.
                self.track_nonneg_assign(&name.name, value, names);
            }
            Stmt::Assign { target, value, .. } => {
                // `_ = expr` — evaluate `expr` for effect, drop the value.
                // There is no storage for `_`, so emit the RHS in void
                // context (its result is discarded) and store nothing.
                if let Expr::Ident { name, .. } = target {
                    if name == "_" {
                        *self.void_context.borrow_mut() = true;
                        let val = self.emit_expr(value, names, out);
                        *self.void_context.borrow_mut() = false;
                        // Discard the result, releasing any refcounted share
                        // it owns (e.g. a `Result` box from `f.close()`).
                        // Push/append return `unit`/receiver so `ty_at` is
                        // `Unit` and no release is emitted for them.
                        if stmt_call_needs_release(self, value, names) {
                            let tmp = names.fresh("_stmt");
                            out.push_str(&format!(
                                "    zz_value {tmp} = {val};\n    (void){tmp};\n    zz_release(&{tmp});\n"
                            ));
                        } else {
                            out.push_str(&format!("    (void)({val});\n"));
                        }
                        return;
                    }
                }

                // Flow fact for the flat-index fast path: a plain `=` sets it
                // from the RHS (`x = x + 1` keeps `x` non-negative), every
                // other write form clears it (see `track_nonneg_assign`).
                if let Expr::Ident { name, .. } = target {
                    self.track_nonneg_assign(name, value, names);
                }

                // Fast-path: `s = s + <rhs>` where `s` is a string
                // (zz_value). Emit in-place append shims instead of
                // clone+binop+assign so the capacity-aware path in
                // zz_str_append_* fires with amortized O(1) growth.
                // Without this, zz_clone() bumps refs and breaks the
                // refs==1 fast path in the runtime — and chained cats
                // (`s = s + a + b + c`) lower to nested temporaries that
                // each copy the whole accumulator (O(N^2), GB-scale).
                //
                // SAFETY: must only fire when the target and every
                // appended term are strings.
                //   - target type must NOT be a scalar (int64_t/double/bool).
                //   - each term must be a Str literal, a string-typed
                //     Ident/Path, or a str() conversion (owned temp that
                //     is appended then released).
                // Anything else bails to the generic path below.
                // Any reassignment breaks the literal-length association
                // until proven otherwise (re-inserted below for array
                // literals on the generic path). Same for index
                // forwarding (plus any literal mentioning the target —
                // the C local is reused, so stored texts would go stale).
                if let Expr::Ident { name, .. } = target {
                    names.invalidate_array_len(name);
                    names.invalidate_dict_len(name);
                    names.invalidate_stack_array_elems(name);
                    names.invalidate_const_val(name);
                }
                // `x = arr` aliases the array: the target may mutate the
                // shared buffer, so the source's forwarding dies too.
                // (Runs before the early-return paths below so moves and
                // append-chains inherit it.)
                if let Expr::Ident { name: src, .. } = value {
                    if names.stack_array_elems.contains_key(src) {
                        names.invalidate_stack_array_elems(src);
                    }
                }
                if let Expr::Ident { name: tname, .. } = target {
                    if self.try_emit_str_append_chain(tname, value, names, out)
                        || self.try_emit_str_prepend_chain(tname, value, names, out)
                    {
                        return;
                    }
                }

                // Green closures: a statement-level suspendable RHS
                // suspends instead of parking (pre-scan rejected exotic
                // targets, so the assignment after the label is plain).
                if self.green_active() {
                    self.stmt_direct.set(true);
                }
                // Move-on-self-reassign (`x = vec.push(x, e)` and friends):
                // takes the slot and pushes in place when uniquely owned.
                if self.try_emit_move_assign(target, value, names, out) {
                    return;
                }
                // `state` targets: the slot is a `zz_value`, so emit the
                // value in state-storage form (unboxed structs are boxed
                // into runtime objects) and write it under the state lock.
                if let Some((cid, flag)) = self.state_target_ids(target) {
                    // The RHS is one pure region when it has no calls;
                    // otherwise `emit_state_value`'s children lock their own
                    // regions through `emit_expr` (R1/R2).
                    let name = match target {
                        Expr::Ident { name, .. } => name.clone(),
                        Expr::Path { parts, .. } => parts.join("."),
                        _ => String::new(),
                    };
                    let val = if self.state_region_pure(value) && self.atomic_depth.get() == 0 {
                        self.state_read_batch_depth.set(1);
                        out.push_str("    zz_state_global_lock();\n");
                        let val = self.emit_state_value(value, names, out);
                        out.push_str("    zz_state_global_unlock();\n");
                        self.state_read_batch_depth.set(0);
                        val
                    } else {
                        self.emit_state_value(value, names, out)
                    };
                    self.emit_state_write(&cid, &flag, &name, &val, out);
                    return;
                }
                let val = self.emit_expr(value, names, out);
                // If the RHS expression was already lowered to a raw
                // scalar (int64_t/double/bool), don't try to extract
                // .i/.f/.b — just assign directly. Otherwise the boxed
                // form `(...).i` is invalid C.
                //
                // `expr_emits_raw_scalar` inspects the AST and the name
                // disagree with the actual emitted form (e.g. when the
                // fast-path is bypassed and `zz_binop` is emitted instead
                // of raw arithmetic). Cross-check against the emitted
                // string to avoid assigning a zz_value to an int64_t.
                let ast_says_scalar = expr_emits_raw_scalar(value, names);
                let ident = match value {
                    Expr::Ident { name, .. } => Some(name.as_str()),
                    _ => None,
                };
                let val_is_actually_scalar =
                    crate::context::emitted_is_raw_scalar(&val, names, ident)
                        || (ast_says_scalar && !val.starts_with("zz_"));
                let value_is_scalar = ast_says_scalar || val_is_actually_scalar;
                let value_needs_unbox = !val_is_actually_scalar;
                match target {
                    Expr::Ident { name, .. } => {
                        if let Some(cid) = names.lookup(name.as_str()).map(|s| s.to_string()) {
                            // Check if the target variable is a scalar type
                            if let Some(ctype) =
                                names.lookup_type(name.as_str()).map(|s| s.to_string())
                            {
                                match ctype.as_str() {
                                    "int64_t" | "double" | "bool" => {
                                        if value_is_scalar && !value_needs_unbox {
                                            out.push_str(&format!("    {cid} = {val};\n"));
                                        } else {
                                            let field = match ctype.as_str() {
                                                "int64_t" => ".i",
                                                "double" => ".f",
                                                "bool" => ".b",
                                                _ => "",
                                            };
                                            out.push_str(&format!("    {cid} = ({val}){field};\n"));
                                        }
                                    }
                                    ct if ct.starts_with("zz_struct_")
                                        && names.cell_ptrs.contains_key(name.as_str()) =>
                                    {
                                        // Struct cell: `zz_assign` expects `zz_value *` but
                                        // struct cells are `zz_struct_X *`.  Use a named
                                        // temporary + memcpy to avoid type mismatch.
                                        let tmp = names.fresh("_sval");
                                        out.push_str(&format!(
                                            "    {ct} {tmp} = {val};\n\
                                             memcpy(&{cid}, &{tmp}, sizeof({ct}));\n"
                                        ));
                                    }
                                    ct if ct.starts_with("zz_struct_") => {
                                        // Raw unboxed local, non-cell (#188.2):
                                        // same-type raw values assign
                                        // directly; boxed values unbox
                                        // into place (`zz_assign` only
                                        // takes `zz_value *`).
                                        if let Some(root) = self.unmangled_struct_name(ct) {
                                            let val_is_raw = match value {
                                                Expr::StructInit { name: s, .. } => s == &root,
                                                Expr::Ident { name: v, .. } => {
                                                    names.lookup_type(v.as_str()) == Some(ct)
                                                }
                                                Expr::Path { parts, .. } => {
                                                    names.lookup_type(&parts.join(".")) == Some(ct)
                                                }
                                                _ => false,
                                            };
                                            if val_is_raw {
                                                out.push_str(&format!("    {cid} = {val};\n"));
                                            } else {
                                                let tmp = names.fresh("_unbox");
                                                out.push_str(&format!(
                                                    "    zz_value {tmp} = {val};\n"
                                                ));
                                                self.emit_unbox_struct(
                                                    &root, &tmp, &cid, names, out,
                                                );
                                            }
                                        } else {
                                            out.push_str(&format!(
                                                "    zz_assign(&{cid}, {val});\n"
                                            ));
                                        }
                                    }
                                    _ => {
                                        out.push_str(&format!("    zz_assign(&{cid}, {val});\n"));
                                    }
                                }
                            } else {
                                out.push_str(&format!("    zz_assign(&{cid}, {val});\n"));
                            }
                            // Re-associate the target with a fresh array
                            // literal length when the RHS is one (plus
                            // index-forwarding elements when pure-scalar).
                            if let Expr::Array { elems, .. } = value {
                                names.set_array_len(name, elems.len());
                                self.record_array_elems(name, elems, &val, names);
                            }
                        }
                    }
                    Expr::Path { parts, .. } => {
                        let joined = parts.join(".");
                        // Field write on a `state` binding (`cfg.x = v`,
                        // `cfg.a.b = v`): the slot is a shared boxed object,
                        // so mutate it under the state lock. Field stores
                        // detach a shared header first, leaving concurrent
                        // readers their snapshot (value semantics).
                        if let Some((sname, fields)) = self.state_field_path(parts) {
                            let cid = Lowerer::state_cid(&sname);
                            let (boxed_val, boxed_needs_release) =
                                self.box_index_store_value(value, val.clone(), names, out);
                            out.push_str(&format!("    zz_state_write_lock(\"{sname}\");\n"));
                            let mut parents = vec![cid];
                            for field in &fields[..fields.len() - 1] {
                                let parent = parents.last().cloned().unwrap_or_default();
                                let tmp = names.fresh("_sf");
                                out.push_str(&format!(
                                    "    zz_value {tmp} = zz_object_get_field(&{parent}, \"{field}\");\n"
                                ));
                                parents.push(tmp);
                            }
                            let leaf_parent = parents.last().cloned().unwrap_or_default();
                            let leaf = fields.last().cloned().unwrap_or_default();
                            out.push_str(&format!(
                                "    zz_object_set_field(&{leaf_parent}, \"{leaf}\", {boxed_val});\n"
                            ));
                            if boxed_needs_release {
                                out.push_str(&format!("    zz_release(&{boxed_val});\n"));
                            }
                            // Value semantics: land each intermediate object
                            // back into its parent, then drop the temps.
                            for i in (0..parents.len() - 1).rev() {
                                out.push_str(&format!(
                                    "    zz_object_set_field(&{}, \"{}\", {});\n",
                                    parents[i],
                                    fields[i],
                                    parents[i + 1]
                                ));
                            }
                            for tmp in &parents[1..] {
                                out.push_str(&format!("    zz_release(&{tmp});\n"));
                            }
                            out.push_str(&format!("    zz_state_write_unlock(\"{sname}\");\n"));
                            return;
                        }
                        // Handle struct field assignment: p.x = 99 or r.origin.x = 42
                        if parts.len() == 2 {
                            if let Some(base_cid) = names.lookup(&parts[0]) {
                                if let Some(base_type) = names.lookup_type(&parts[0]) {
                                    if self.is_struct_type_str(base_type) {
                                        // Scalar field assignment: p.x = <val>
                                        if let Some(field_type) =
                                            self.field_type_from_struct(base_type, &parts[1])
                                        {
                                            let final_val = match field_type {
                                                "int64_t" if !value_is_scalar => {
                                                    format!("({val}).i")
                                                }
                                                "double" if !value_is_scalar => {
                                                    format!("({val}).f")
                                                }
                                                "bool" if !value_is_scalar => format!("({val}).b"),
                                                _ => val,
                                            };
                                            out.push_str(&format!(
                                                "    ({base_cid}).{field_name} = {final_val};\n",
                                                field_name = parts[1]
                                            ));
                                            return;
                                        }
                                        // Promoted assignment through an
                                        // embedded struct: `u.id = 1` writes
                                        // `(u).Base.id`.
                                        if let Some(root) = self.unmangled_struct_name(base_type) {
                                            if let Some((chain, leaf)) =
                                                self.resolve_access_chain(&root, &parts[1..])
                                            {
                                                let final_val = match leaf.as_str() {
                                                    "int64_t" if !value_is_scalar => {
                                                        format!("({val}).i")
                                                    }
                                                    "double" if !value_is_scalar => {
                                                        format!("({val}).f")
                                                    }
                                                    "bool" if !value_is_scalar => {
                                                        format!("({val}).b")
                                                    }
                                                    _ => val,
                                                };
                                                let mut lhs = format!("({base_cid})");
                                                for p in &chain {
                                                    lhs = format!("({lhs}).{p}");
                                                }
                                                out.push_str(&format!(
                                                    "    {lhs} = {final_val};\n"
                                                ));
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if parts.len() == 3 {
                            // Nested field: r.origin.x = 42
                            if let Some(base_cid) = names.lookup(&parts[0]) {
                                if let Some(base_type) = names.lookup_type(&parts[0]) {
                                    if self.is_struct_type_str(base_type) {
                                        // General promotion-aware resolution
                                        // first (covers direct chains and
                                        // embedded hops of any depth).
                                        if let Some(root) = self.unmangled_struct_name(base_type) {
                                            if let Some((chain, leaf)) =
                                                self.resolve_access_chain(&root, &parts[1..])
                                            {
                                                let final_val = match leaf.as_str() {
                                                    "int64_t" if !value_is_scalar => {
                                                        format!("({val}).i")
                                                    }
                                                    "double" if !value_is_scalar => {
                                                        format!("({val}).f")
                                                    }
                                                    "bool" if !value_is_scalar => {
                                                        format!("({val}).b")
                                                    }
                                                    _ => val,
                                                };
                                                let mut lhs = format!("({base_cid})");
                                                for p in &chain {
                                                    lhs = format!("({lhs}).{p}");
                                                }
                                                out.push_str(&format!(
                                                    "    {lhs} = {final_val};\n"
                                                ));
                                                return;
                                            }
                                        }
                                        if let Some(field1_type) =
                                            self.field_type_from_struct(base_type, &parts[1])
                                        {
                                            if let Some(leaf_type) =
                                                self.field_type_from_struct(field1_type, &parts[2])
                                            {
                                                let final_val = match leaf_type {
                                                    "int64_t" if !value_is_scalar => {
                                                        format!("({val}).i")
                                                    }
                                                    "double" if !value_is_scalar => {
                                                        format!("({val}).f")
                                                    }
                                                    "bool" if !value_is_scalar => {
                                                        format!("({val}).b")
                                                    }
                                                    _ => val,
                                                };
                                                out.push_str(&format!(
                                                    "    (({base_cid}).{f1}).{f2} = {final_val};\n",
                                                    f1 = parts[1],
                                                    f2 = parts[2]
                                                ));
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // Deep chains (`a.b.c.d = v`): promotion-aware
                        // resolution for unboxed structs.
                        if parts.len() > 3 {
                            if let Some(base_cid) = names.lookup(&parts[0]) {
                                if let Some(base_type) = names.lookup_type(&parts[0]) {
                                    if self.is_struct_type_str(base_type) {
                                        if let Some(root) = self.unmangled_struct_name(base_type) {
                                            if let Some((chain, leaf)) =
                                                self.resolve_access_chain(&root, &parts[1..])
                                            {
                                                let final_val = match leaf.as_str() {
                                                    "int64_t" if !value_is_scalar => {
                                                        format!("({val}).i")
                                                    }
                                                    "double" if !value_is_scalar => {
                                                        format!("({val}).f")
                                                    }
                                                    "bool" if !value_is_scalar => {
                                                        format!("({val}).b")
                                                    }
                                                    _ => val,
                                                };
                                                let mut lhs = format!("({base_cid})");
                                                for p in &chain {
                                                    lhs = format!("({lhs}).{p}");
                                                }
                                                out.push_str(&format!(
                                                    "    {lhs} = {final_val};\n"
                                                ));
                                                return;
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        // Boxed struct field assignment, direct or promoted
                        // (`u.id = 1`): lowers to runtime
                        // `zz_object_set_field`, which promotes through
                        // embedded structs in C. Only fires for checker-known
                        // structs so dict/dot targets keep their old path.
                        // A `zz_value` local with struct type holds a
                        // runtime object (e.g. from a struct-returning
                        // call); raw unboxed locals (`zz_struct_X` C type)
                        // were already handled by the direct paths above.
                        if parts.len() >= 2 {
                            if let Some(base_cid) = names.lookup(&parts[0]).map(str::to_string) {
                                if let Some(zz_checker::Type::Struct(sname, _)) =
                                    names.checker_types.get(&parts[0]).cloned()
                                {
                                    let base_is_raw = names
                                        .lookup_type(&parts[0])
                                        .map(|t| t.starts_with("zz_struct_"))
                                        .unwrap_or(false);
                                    if !base_is_raw {
                                        if let Some((chain, _leaf)) =
                                            self.resolve_access_chain(&sname, &parts[1..])
                                        {
                                            let boxed = box_scalar_operand(value, names, &val);
                                            if chain.len() == 1 {
                                                out.push_str(&format!(
                                                    "    zz_object_set_field(&{base_cid}, \"{}\", {boxed});\n",
                                                    chain[0]
                                                ));
                                            } else {
                                                // Walk down with temps, set
                                                // the leaf, write back up
                                                // (value semantics, like
                                                // the VM's assign_path).
                                                let mut tmps = vec![base_cid];
                                                for f in &chain[..chain.len() - 1] {
                                                    let tmp = names.fresh("_sobj");
                                                    // `tmps` is seeded with `base_cid`, so `last()` is
                                                    // always Some; `unwrap_or_default` avoids a panic.
                                                    let parent =
                                                        tmps.last().cloned().unwrap_or_default();
                                                    out.push_str(&format!(
                                                        "    zz_value {tmp} = zz_object_get_field(&{parent}, \"{f}\");\n"
                                                    ));
                                                    tmps.push(tmp);
                                                }
                                                // `tmps` is non-empty here; `unwrap_or_default` avoids a panic.
                                                let leaf_parent =
                                                    tmps.last().cloned().unwrap_or_default();
                                                let leaf_field =
                                                    chain.last().map(String::as_str).unwrap_or("");
                                                out.push_str(&format!(
                                                    "    zz_object_set_field(&{leaf_parent}, \"{leaf_field}\", {boxed});\n",
                                                ));
                                                for (i, f) in chain[..chain.len() - 1]
                                                    .iter()
                                                    .enumerate()
                                                    .rev()
                                                {
                                                    out.push_str(&format!(
                                                        "    zz_object_set_field(&{}, \"{f}\", zz_clone({}));\n",
                                                        tmps[i], tmps[i + 1]
                                                    ));
                                                }
                                            }
                                            return;
                                        }
                                    }
                                }
                            }
                        }

                        // Standard variable assignment via path
                        if let Some(cid) = names.lookup(&joined) {
                            // Check if the target variable is a scalar type
                            if let Some(ctype) = names.lookup_type(&joined) {
                                match ctype {
                                    "int64_t" | "double" | "bool" => {
                                        if value_is_scalar && !value_needs_unbox {
                                            out.push_str(&format!("    {cid} = {val};\n"));
                                        } else {
                                            let field = match ctype {
                                                "int64_t" => ".i",
                                                "double" => ".f",
                                                "bool" => ".b",
                                                _ => "",
                                            };
                                            out.push_str(&format!("    {cid} = ({val}){field};\n"));
                                        }
                                    }
                                    _ => {
                                        out.push_str(&format!("    zz_assign(&{cid}, {val});\n"));
                                    }
                                }
                            } else {
                                out.push_str(&format!("    zz_assign(&{cid}, {val});\n"));
                            }
                        }
                    }
                    Expr::Index { obj, index, .. } => {
                        // `obj[idx] = v` — runtime-dispatched write (arrays/dicts).
                        // A store may change any element: drop index
                        // forwarding for the root binding (plus dependents).
                        if let Some(root) = Self::store_root_ident(obj) {
                            let root = root.to_string();
                            names.invalidate_stack_array_elems(&root);
                            // `d[k] = v` mutates the dict, so a previously
                            // cached `len(d)` (constant-folded from the
                            // literal size) must not stay valid.
                            names.invalidate_dict_len(&root);
                        }
                        let (boxed_val, boxed_needs_release) =
                            self.box_index_store_value(value, val.clone(), names, out);

                        // Fresh dict fast path: `d[k] = v` where d is a
                        // fresh local dict. Write directly to entries[]
                        // instead of going through zz_index_set (no hash
                        // probe, no key clone, no tag dispatch). If the dict
                        // is full, fall back to zz_index_set.
                        if !self.green_active() {
                            if let Expr::Ident {
                                name: dict_name, ..
                            } = obj.as_ref()
                            {
                                if names.fresh_dict_locals.contains(dict_name) {
                                    let len_cid =
                                        names.lookup_or_name(&format!("{}_len", dict_name));
                                    let cap_cid =
                                        names.lookup_or_name(&format!("{}_cap", dict_name));
                                    let cid = names
                                        .lookup(dict_name)
                                        .map(str::to_string)
                                        .unwrap_or_else(|| dict_name.clone());
                                    // Emit key expression
                                    let key_raw = self.emit_expr(index, names, out);
                                    let key = box_scalar_operand(index, names, &key_raw);
                                    let func = names.current_scope.clone();
                                    // Fast path: direct entries[] write when there's room.
                                    // Fall back to zz_index_set when the dict is full.
                                    // Duplicate check goes through zz_dict_find so a
                                    // grown dict uses its hash index instead of a linear
                                    // scan (which made a fill loop O(n^2)).
                                    out.push_str("    { int _e = 0; size_t _dpos = 0; if (");
                                    out.push_str(&len_cid);
                                    out.push_str(" < ");
                                    out.push_str(&cap_cid);
                                    out.push_str(") {\n      if (zz_dict_find(");
                                    out.push_str(&cid);
                                    out.push_str(".dict, ");
                                    out.push_str(&key);
                                    out.push_str(", &_dpos)) {\n        zz_assign(&");
                                    out.push_str(&cid);
                                    out.push_str(".dict->entries[_dpos].val, ");
                                    out.push_str(&boxed_val);
                                    out.push_str(");\n      } else {\n        ");
                                    out.push_str(&cid);
                                    out.push_str(".dict->entries[");
                                    out.push_str(&len_cid);
                                    out.push_str("].key = zz_clone(");
                                    out.push_str(&key);
                                    out.push_str(");\n        zz_assign(&");
                                    out.push_str(&cid);
                                    out.push_str(".dict->entries[");
                                    out.push_str(&len_cid);
                                    out.push_str("].val, ");
                                    out.push_str(&boxed_val);
                                    out.push_str(");\n        ");
                                    out.push_str(&cid);
                                    out.push_str(".dict->has_heap_keys = 1;\n        ");
                                    out.push_str(&cid);
                                    out.push_str(
                                        ".dict->has_heap_values = 1;
        ",
                                    );
                                    out.push_str(&cid);
                                    out.push_str(
                                        ".dict->len++;
        ",
                                    );
                                    // Keep the runtime-owned hash index in sync;
                                    // zz_dict_idx_insert builds it lazily once the
                                    // dict outgrows the linear lane. Without this,
                                    // zz_dict_find would miss every appended key
                                    // as soon as an index exists (duplicate append).
                                    out.push_str("        zz_dict_idx_insert(");
                                    out.push_str(&cid);
                                    out.push_str(".dict, ");
                                    out.push_str(&cid);
                                    out.push_str(".dict->len - 1);\n");
                                    // Sync the local len tracker so a subsequent
                                    // insert on the same dict sees the updated
                                    // length (and finds duplicate keys).
                                    out.push_str("        ");
                                    out.push_str(&len_cid);
                                    out.push_str(" = ");
                                    out.push_str(&cid);
                                    out.push_str(".dict->len;\n");
                                    out.push_str(
                                        "      }\n    } else {
      zz_index_set(&",
                                    );
                                    out.push_str(&cid);
                                    out.push_str(", ");
                                    out.push_str(&key);
                                    out.push_str(", ");
                                    out.push_str(&boxed_val);
                                    out.push_str(", &_e);\n      if (_e) { zz_index_trap(");
                                    out.push_str(&cid);
                                    out.push_str(", ");
                                    out.push_str(&key);
                                    out.push_str(", \"");
                                    out.push_str(&func);
                                    out.push_str("\"); }\n      ");
                                    out.push_str(&len_cid);
                                    out.push_str(" = ");
                                    out.push_str(&cid);
                                    out.push_str(".dict->len;\n      ");
                                    out.push_str(&cap_cid);
                                    out.push_str(" = ");
                                    out.push_str(&cid);
                                    out.push_str(".dict->cap;\n    }\n    }\n");
                                    // Release caller's shares: zz_assign retained
                                    // val for the slot, zz_clone copied key.
                                    // Only release when key is an lvalue identifier
                                    // (not an immediate like zz_int(v1), which
                                    // cannot be addressed).
                                    if key.chars().next().is_some_and(|c| {
                                        c.is_ascii_lowercase() && !key.starts_with("zz_")
                                    }) {
                                        out.push_str(&format!("    zz_release(&{key});\n"));
                                    }
                                    if boxed_needs_release {
                                        out.push_str(&format!("    zz_release(&{boxed_val});\n"));
                                    }
                                    return;
                                }
                            }
                        }

                        // Nested flat rows: `rows[i][j] = v`. The row handle is
                        // loaded through the outer element with the same
                        // bounds trap as scalar flats, then the write is a
                        // direct store into the row buffer — no boxed
                        // read-modify-write chain and no copy-on-write.
                        if !self.green_active() {
                            if let Expr::Index {
                                obj: root,
                                index: i_expr,
                                ..
                            } = obj.as_ref()
                            {
                                if let Some((rows_name, inner)) =
                                    self.flat_rows_receiver(root, names)
                                {
                                    if let (Some(buf_cid), Some(len_cid)) = (
                                        names.lookup(&rows_name).map(str::to_string),
                                        names
                                            .lookup(&format!("{rows_name}_len"))
                                            .map(str::to_string),
                                    ) {
                                        let func = names.current_scope.clone();
                                        let i_chk = self.flat_index_checked(
                                            i_expr, &len_cid, &func, names, out,
                                        );
                                        let rtmp = names.fresh("_frow");
                                        let j_chk = self.flat_index_checked(
                                            index,
                                            &format!("({rtmp}).len"),
                                            &func,
                                            names,
                                            out,
                                        );
                                        let raw = self
                                            .flat_store_raw_value(value, &val, &boxed_val, &inner);
                                        out.push_str(&format!(
                                            "    {{ zz_flat_row {rtmp} = ({buf_cid})[{i_chk}];\n      (({inner} *)({rtmp}).data)[{j_chk}] = {raw}; }}\n"
                                        ));
                                        return;
                                    }
                                }
                            }
                        }

                        // Bounds-check elimination for array writes:
                        // `for k in 0..n { ... flags[k] = ... }` where flags.len == n
                        // → direct flat `flags[k] = v` (no bounds check, no COW).
                        // Boxed arrays use `zz_array_set_raw` (no bounds branch,
                        // but still handles copy-on-write).
                        //
                        // Also handles literal indices (`flags[0] = false` when
                        // `0 < flags.len`) and while-loop indices
                        // (`while j < n { flags[j] = false }` where `j < n`).
                        let (bounds_eliminated, idx_raw_opt) = match &**index {
                            zz_frontend::ast::Expr::Ident { name, .. } => {
                                // Loop variable bounded by array length.
                                if let Some(bound) = names.loop_bounds.get(name) {
                                    if let Some(arr_name) = match &**obj {
                                        Expr::Ident { name, .. } => Some(name.clone()),
                                        _ => None,
                                    } {
                                        if let Some(len_expr) = names.array_len_exprs.get(&arr_name)
                                        {
                                            if bound == len_expr {
                                                (
                                                    true,
                                                    Some(self.flat_index_expr(index, names, out)),
                                                )
                                            } else {
                                                (false, None)
                                            }
                                        } else {
                                            (false, None)
                                        }
                                    } else {
                                        (false, None)
                                    }
                                } else {
                                    (false, None)
                                }
                            }
                            // Literal integer index: bounds-eliminated when
                            // the literal is within the known array length.
                            zz_frontend::ast::Expr::Int { value, .. } => {
                                if let Some(arr_name) = match &**obj {
                                    Expr::Ident { name, .. } => Some(name.clone()),
                                    _ => None,
                                } {
                                    if let Some(_len_expr) = names.array_len_exprs.get(&arr_name) {
                                        // len_expr is e.g. "n" or "(__b.i - __a.i)".
                                        // We can't compare at compile time, but
                                        // the caller (e.g. `if n > 0 { flags[0] }`)
                                        // guarantees the index is in bounds.
                                        // Conservative: only eliminate when
                                        // the index is a small non-negative
                                        // literal (0 or 1) and the array
                                        // length is known to be >= 2
                                        // (guaranteed by `if n > 1` guards).
                                        if *value <= 1 {
                                            (true, Some(value.to_string()))
                                        } else {
                                            (false, None)
                                        }
                                    } else {
                                        (false, None)
                                    }
                                } else {
                                    (false, None)
                                }
                            }
                            _ => {
                                // `c[i * n + j] = v` on an `n * n` buffer with
                                // `i < n` and `j < n` is provably in bounds.
                                if let Expr::Ident { name, .. } = &**obj {
                                    if crate::context::flat_arith_index_in_bounds(
                                        index, name, names,
                                    ) {
                                        (true, Some(self.flat_index_expr(index, names, out)))
                                    } else {
                                        (false, None)
                                    }
                                } else {
                                    (false, None)
                                }
                            }
                        };

                        if bounds_eliminated {
                            if let Some(i_raw) = idx_raw_opt {
                                // Check if the array home is flat (bool * / int64_t * / double *)
                                // or boxed (zz_value).
                                let home_is_flat = match obj.as_ref() {
                                    Expr::Ident { name, .. } => names
                                        .lookup_type(name)
                                        .map(|t| {
                                            t.ends_with(" *")
                                                && (t.starts_with("bool *")
                                                    || t.starts_with("int64_t *")
                                                    || t.starts_with("double *"))
                                        })
                                        .unwrap_or(false),
                                    _ => false,
                                };

                                if home_is_flat {
                                    // Direct flat store: home[i] = raw_val. No bounds
                                    // check, no COW, no refcount.
                                    if let Some(home) = self.index_store_home(obj, names) {
                                        let elem = match obj.as_ref() {
                                            Expr::Ident { name, .. } => names
                                                .lookup_type(name)
                                                .and_then(|t| t.strip_suffix(" *"))
                                                .unwrap_or("int64_t"),
                                            _ => "int64_t",
                                        };
                                        let raw_val = self
                                            .flat_store_raw_value(value, &val, &boxed_val, elem);
                                        out.push_str(&format!(
                                            "    {home}[{i_raw}] = {raw_val};\n"
                                        ));
                                        return;
                                    }
                                } else {
                                    // Boxed array: zz_array_set_raw (no bounds branch,
                                    // but handles COW).
                                    if let Some(home) = self.index_store_home(obj, names) {
                                        let func = names.current_scope.clone();
                                        out.push_str(&format!(
                                            "    {{ int _e = 0; zz_array_set_raw(&{home}, {i_raw}, {boxed_val}, &_e);\n"
                                        ));
                                        // `zz_array_set_raw` clones `v` but does not
                                        // release the caller's share; a boxed struct
                                        // RHS owns a share the caller must drop.
                                        if boxed_needs_release {
                                            out.push_str(&format!(
                                                "      zz_release(&{boxed_val});\n"
                                            ));
                                        }
                                        out.push_str(&format!(
                                            "      if (_e) {{ zz_index_trap({home}, zz_int({i_raw}), \"{func}\"); }} }}\n"
                                        ));
                                        return;
                                    }
                                    // Computed base: clone obj, then raw set + write back.
                                    let o = self.emit_expr(obj, names, out);
                                    let wb = names.fresh("_wbs");
                                    let func = names.current_scope.clone();
                                    out.push_str(&format!(
                                        "    {{ int _e = 0; zz_value {wb} = zz_clone({o});\n"
                                    ));
                                    out.push_str(&format!(
                                        "      zz_array_set_raw(&{wb}, {i_raw}, {boxed_val}, &_e);\n"
                                    ));
                                    // `zz_array_set_raw` clones `v` but does not
                                    // release the caller's share; a boxed struct
                                    // RHS owns a share the caller must drop.
                                    if boxed_needs_release {
                                        out.push_str(&format!("      zz_release(&{boxed_val});\n"));
                                    }
                                    out.push_str(&format!(
                                        "      if (_e) {{ zz_index_trap({wb}, zz_int({i_raw}), \"{func}\"); }}\n"
                                    ));
                                    self.emit_store_writeback(obj, &wb, names, out);
                                    out.push_str("    }\n");
                                    return;
                                }
                            }
                        }

                        if let Some(home) = self.index_store_home(obj, names) {
                            // Flat scalar array (bool * / int64_t * / double *):
                            // always emit a flat store with a runtime bounds
                            // check via zz_flat_index. This path is reached when
                            // bounds-check elimination could not prove the index
                            // in bounds (e.g. while-loop indices), and the old
                            // boxed `zz_index_set(&{home}, ...)` would pass a
                            // `bool **` where a `zz_value *` is expected.
                            let (flat_home, arr_name) = match obj.as_ref() {
                                Expr::Ident { name, .. } => {
                                    let is_flat = names
                                        .lookup_type(name)
                                        .map(|t| {
                                            t.ends_with(" *")
                                                && (t.starts_with("bool *")
                                                    || t.starts_with("int64_t *")
                                                    || t.starts_with("double *"))
                                        })
                                        .unwrap_or(false);
                                    (is_flat, name.clone())
                                }
                                _ => (false, String::new()),
                            };
                            if flat_home {
                                let i_raw = self.flat_index_expr(index, names, out);
                                // Flat locals track the live length in
                                // `{name}_len` (a `push` can grow the buffer);
                                // `array_len_exprs` is the static elision bound.
                                let len_cid = if names.flat_locals.contains(&arr_name) {
                                    names.lookup_or_name(&format!("{arr_name}_len"))
                                } else {
                                    names
                                        .array_len_exprs
                                        .get(&arr_name)
                                        .cloned()
                                        .unwrap_or_else(|| {
                                            names.lookup_or_name(&format!("{arr_name}_len"))
                                        })
                                };
                                let func = names.current_scope.clone();
                                let elem = names
                                    .lookup_type(&arr_name)
                                    .and_then(|t| t.strip_suffix(" *"))
                                    .unwrap_or("int64_t");
                                let raw_val =
                                    self.flat_store_raw_value(value, &val, &boxed_val, elem);
                                let i_chk =
                                    self.flat_index_wrap(index, &i_raw, &len_cid, &func, names);
                                out.push_str(&format!(
                                    "    {{ int _e = 0; {home}[{i_chk}] = {raw_val}; }}\n"
                                ));
                                return;
                            }
                            let i = self.emit_expr(index, names, out);
                            // Box a scalar index to a zz_value.
                            let i_boxed = self.box_index_arg(index, i, names);
                            // Direct home: detach-on-write inside
                            // zz_index_set handles sharing with zero
                            // copies in the unique case.
                            let func = names.current_scope.clone();
                            out.push_str(&format!(
                                "    {{ int _e = 0; zz_value _si __attribute__((cleanup(zz_release))) = {i_boxed}; zz_index_set(&{home}, _si, {boxed_val}, &_e);\n"
                            ));
                            out.push_str(&format!(
                                "      if (_e) {{ zz_index_trap({home}, _si, \"{func}\"); }} }}\n"
                            ));
                        } else {
                            // Computed base: owned temp, store, write back
                            // (VM shape — plain reads would alias).
                            let o = self.emit_expr(obj, names, out);
                            let i = self.emit_expr(index, names, out);
                            // Box a scalar index to a zz_value.
                            let i_boxed = self.box_index_arg(index, i, names);
                            let wb = names.fresh("_wbs");
                            let func = names.current_scope.clone();
                            out.push_str(&format!(
                                "    {{ int _e = 0; zz_value {wb} = zz_clone({o}); zz_value _si __attribute__((cleanup(zz_release))) = {i_boxed};\n"
                            ));
                            out.push_str(&format!(
                                "      zz_index_set(&{wb}, _si, {boxed_val}, &_e);\n"
                            ));
                            out.push_str(&format!(
                                "      if (_e) {{ zz_index_trap({wb}, _si, \"{func}\"); }}\n"
                            ));
                            self.emit_store_writeback(obj, &wb, names, out);
                            out.push_str("    }\n");
                        }
                    }
                    Expr::Field { obj, name, .. } => {
                        // `obj.field = v` with a computed receiver (plain
                        // Ident/Path receivers go through their own arms
                        // above): temp + set + write back (VM shape).
                        // `zz_object_set_field` detaches shared headers
                        // internally; the write-back lands the result.
                        // Like index stores, drop forwarding for the root.
                        if let Some(root) = Self::store_root_ident(obj) {
                            let root = root.to_string();
                            names.invalidate_stack_array_elems(&root);
                        }
                        let o = self.emit_expr(obj, names, out);
                        let (boxed_val, boxed_needs_release) =
                            self.box_index_store_value(value, val.clone(), names, out);
                        let tmp = names.fresh("_wbf");
                        out.push_str(&format!("    {{ zz_value {tmp} = zz_clone({o});\n"));
                        out.push_str(&format!(
                            "      zz_object_set_field(&{tmp}, \"{name}\", {boxed_val});\n"
                        ));
                        // `zz_object_set_field` clones `val` but does not
                        // release it; a boxed struct RHS owns a share the
                        // caller must drop.
                        if boxed_needs_release {
                            out.push_str(&format!("      zz_release(&{boxed_val});\n"));
                        }
                        self.emit_store_writeback(obj, &tmp, names, out);
                        out.push_str("    }\n");
                    }
                    _ => {}
                }
            }
            Stmt::CompoundAssign {
                target,
                op,
                value,
                span,
                ..
            } => {
                // State variable CompoundAssign: atomic RMW under a single
                // state lock (separate lock/unlock for read+write would race
                // under concurrent tasks).
                let state_cid = match target {
                    Expr::Ident { name, .. } if self.state_set.contains(name.as_str()) => {
                        Some(Lowerer::state_cid(name.as_str()))
                    }
                    Expr::Path { parts, .. } if self.state_set.contains(&parts.join(".")) => {
                        Some(Lowerer::state_cid(&parts.join(".")))
                    }
                    _ => None,
                };
                if let Some(cid) = state_cid {
                    let flag = format!("{}_init", cid);
                    let val = self.emit_expr(value, names, out);
                    let tmp_cur = names.fresh("_cur");
                    let op_sym = crate::context::binop_runtime_op(op);
                    let name_str = match target {
                        Expr::Ident { name, .. } => name.as_str().to_string(),
                        Expr::Path { parts, .. } => parts.join("."),
                        _ => unreachable!(),
                    };
                    self.emit_state_rmw(&cid, &flag, &name_str, &tmp_cur, op_sym, &val, out);
                    return;
                }
                // RHS first (same order as `=`).
                match target {
                    Expr::Ident { .. } | Expr::Path { .. } => {
                        // Side-effect-free receivers: delegate to the plain
                        // Assign path with `target = target OP value`,
                        // inheriting scalar fast paths, string-append, struct
                        // paths, and array-len tracking identically.
                        let synthetic = Stmt::Assign {
                            target: target.clone(),
                            value: Expr::Binary {
                                op: *op,
                                left: Box::new(target.clone()),
                                right: Box::new(value.clone()),
                                span: *span,
                                node_id: zz_frontend::ast::NodeId::default(),
                            },
                            span: *span,
                            node_id: zz_frontend::ast::NodeId::default(),
                        };
                        self.emit_stmt(&synthetic, names, out, is_tail);
                    }
                    Expr::Index { obj, index, .. } => {
                        // Single evaluation of each side, then read →
                        // boxed zz_binop → write (index bound once in
                        // `_ci`, never evaluated twice). The store kills
                        // index forwarding for the root binding (plus
                        // dependents). NOTE: side-effect order here is
                        // source order (base, index, value), matching
                        // the VM since the zzc-codec slice (spec §7,
                        // pinned by edge_index_store_order).
                        if let Some(root) = Self::store_root_ident(obj) {
                            let root = root.to_string();
                            names.invalidate_stack_array_elems(&root);
                        }
                        let rhs = self.emit_expr(value, names, out);
                        let (rhs_boxed, rhs_needs_release) =
                            self.box_index_store_value(value, rhs, names, out);
                        let cop = binop_runtime_op(op);
                        if let Some(home) = self.index_store_home(obj, names) {
                            let i = self.emit_expr(index, names, out);
                            let i_boxed = self.box_index_arg(index, i, names);
                            // Bind the index once: the get and the set
                            // below must not evaluate it twice (side
                            // effects would fire twice — observed as a
                            // double log in differential probes).
                            let func = names.current_scope.clone();
                            out.push_str(&format!(
                                "    {{ int _e = 0; zz_value _ci = {i_boxed}; zz_value _cc = zz_index_get({home}, _ci, &_e);\n"
                            ));
                            out.push_str(&format!(
                                "      if (_e) {{ zz_index_trap({home}, _ci, \"{func}\"); }}\n"
                            ));
                            out.push_str(&format!(
                                "      zz_value _cr = zz_binop({cop}, _cc, {rhs_boxed});\n"
                            ));
                            // `zz_binop` does not release its inputs; a boxed
                            // struct RHS owns a share the caller must drop.
                            if rhs_needs_release {
                                out.push_str(&format!("      zz_release(&{rhs_boxed});\n"));
                            }
                            out.push_str(&format!("      zz_index_set(&{home}, _ci, _cr, &_e);\n"));
                            out.push_str(&format!(
                                "      if (_e) {{ zz_index_trap({home}, _ci, \"{func}\"); }} }}\n"
                            ));
                        } else {
                            let o = self.emit_expr(obj, names, out);
                            let i = self.emit_expr(index, names, out);
                            let i_boxed = self.box_index_arg(index, i, names);
                            let func = names.current_scope.clone();
                            out.push_str(&format!(
                                "    {{ int _e = 0; zz_value _co = zz_clone({o}); zz_value _ci = {i_boxed};\n"
                            ));
                            out.push_str("      zz_value _cc = zz_index_get(_co, _ci, &_e);\n");
                            out.push_str(&format!(
                                "      if (_e) {{ zz_index_trap(_co, _ci, \"{func}\"); }}\n"
                            ));
                            out.push_str(&format!(
                                "      zz_value _cr = zz_binop({cop}, _cc, {rhs_boxed});\n"
                            ));
                            // `zz_binop` does not release its inputs; a boxed
                            // struct RHS owns a share the caller must drop.
                            if rhs_needs_release {
                                out.push_str(&format!("      zz_release(&{rhs_boxed});\n"));
                            }
                            out.push_str("      zz_index_set(&_co, _ci, _cr, &_e);\n");
                            out.push_str(&format!(
                                "      if (_e) {{ zz_index_trap(_co, _ci, \"{func}\"); }}\n"
                            ));
                            self.emit_store_writeback(obj, "_co", names, out);
                            out.push_str("    }\n");
                        }
                    }
                    Expr::Field { .. } => {
                        // Delegate to the plain `=` Field arm (temp +
                        // set + write back) with `target = target OP
                        // value`, like Ident/Path above. The plain arm
                        // evaluates each side once, receiver first.
                        let synthetic = Stmt::Assign {
                            target: target.clone(),
                            value: Expr::Binary {
                                op: *op,
                                left: Box::new(target.clone()),
                                right: Box::new(value.clone()),
                                span: *span,
                                node_id: zz_frontend::ast::NodeId::default(),
                            },
                            span: *span,
                            node_id: zz_frontend::ast::NodeId::default(),
                        };
                        self.emit_stmt(&synthetic, names, out, is_tail);
                    }
                    _ => {}
                }
            }
            Stmt::Expr(e) => {
                // Tail expressions in branch/function bodies are captured
                // into a temp so enclosing `return` can reuse the value;
                // the temp assignment still executes side effects.
                if is_tail {
                    // A tail `if/else` is intentionally not lowered here:
                    // `emit_block_value` / `last_stmt_value` /
                    // `emit_tail_branch` re-emit it once as a value
                    // expression, capturing both its arm side effects and
                    // its result. Lowering it here as a void statement too
                    // would run the arm side effects twice, since the `if`
                    // is both a statement and the block's tail value.
                    // Call/needs_temp tails are captured into `__tail`
                    // below and read once by `emit_block_value`, so they
                    // keep their in-place lowering.
                    if matches!(e, Expr::Call { .. })
                        || (needs_temp(e) && !matches!(e, Expr::If { .. }))
                    {
                        let tmp = format!("__tail{}", names.counter);
                        names.counter += 1;
                        if self.green_active() {
                            self.stmt_direct.set(true);
                        }
                        // `vec.push`/`vec.append` mutate the receiver in
                        // place. Even when the call appears in tail
                        // (expression) position — e.g. a block-tail
                        // `{ row.push(v) }` or a match-arm tail — the
                        // receiver must be updated, mirroring the VM. Lower
                        // such calls in void context so they emit in-place
                        // `zz_vec_append` instead of copy-on-write
                        // `zz_vec_push` on a cloned throwaway, which would
                        // leave the receiver empty (matrix_mul native
                        // SIGSEGV).
                        let val = if let Expr::Call { callee, .. } = e {
                            if callee_is_inplace_push(callee) {
                                *self.void_context.borrow_mut() = true;
                                let val = self.emit_expr(e, names, out);
                                *self.void_context.borrow_mut() = false;
                                val
                            } else {
                                self.emit_expr(e, names, out)
                            }
                        } else {
                            self.emit_expr(e, names, out)
                        };
                        // Box raw scalars for the `zz_value` temp: tail
                        // calls to specialized functions (and scalar
                        // temporaries generally) lower raw. Idempotent —
                        // already-boxed values pass through unchanged.
                        let val = box_scalar_operand(e, names, &val);
                        out.push_str(&format!("    zz_value {tmp} = {val};\n"));
                        names
                            .stack
                            .entry("__tail".to_string())
                            .or_default()
                            .push((tmp.clone(), "zz_value".to_string()));
                    }
                    // leaf tails skipped (no side effect)
                } else if matches!(e, Expr::Call { .. }) {
                    // Mutating-method write-back (mirrors the VM compiler and
                    // `Interp`): `arr.sort()` as a statement must store
                    // the returned array back, since AOT natives take the
                    // array by value and return a new one. `push`/`append`
                    // are already in-place (`zz_vec_append`) and excluded.
                    if let Some((obj, method)) = mutating_method_target(e, names) {
                        // NB: `push`/`append` lower in void context to
                        // in-place `zz_vec_append`, which returns Unit —
                        // writing that back would destroy the array.
                        const WRITEBACK_METHODS: &[&str] =
                            &["pop", "insert", "remove", "reverse", "sort"];
                        let is_struct = names
                            .lookup_type(&obj)
                            .is_some_and(|t| t.starts_with("zz_struct_"));
                        if !is_struct && WRITEBACK_METHODS.contains(&method.as_str()) {
                            if let Some(cid) = names.lookup(&obj).map(|s| s.to_string()) {
                                *self.void_context.borrow_mut() = true;
                                let val = self.emit_expr_stateful(e, names, out);
                                *self.void_context.borrow_mut() = false;
                                out.push_str(&format!("    zz_assign(&{cid}, {val});\n"));
                                return;
                            }
                        }
                    }
                    *self.void_context.borrow_mut() = true;
                    if self.green_active() {
                        self.stmt_direct.set(true);
                    }
                    // Decide up front (immutable) whether the discarded call
                    // result owns a refcounted share that must be released.
                    // `emit_expr` takes &mut self, so capture first.
                    let release_result = stmt_call_needs_release(self, e, names);
                    let val = self.emit_expr_stateful(e, names, out);
                    *self.void_context.borrow_mut() = false;
                    // A discarded statement-position call to a *raising* native
                    // propagates its error: native failures raise in the VM,
                    // so the native must not silently store `Err` and continue.
                    // `zz_native_err_abort` prints the error and exits 1; it
                    // works in any function including the void top-level
                    // prelude where `return` is not valid. Non-raising natives
                    // (e.g. `json.deep_get`) return a storable `Result` value,
                    // so they are not aborted here. For `Ok` results this is a
                    // no-op, so existing behavior is unchanged.
                    if !self.skip_flat_push_grow.get() && self.callee_raises(e) {
                        let tmp = names.fresh("_stmt");
                        out.push_str(&format!(
                            "    zz_value {tmp} = {val};\n    if ({tmp}.tag == ZZ_RESULT_ERR) {{ zz_native_err_abort({tmp}); }}\n"
                        ));
                        if release_result {
                            out.push_str(&format!("    zz_release(&{tmp});\n"));
                        } else {
                            out.push_str(&format!("    (void){tmp};\n"));
                        }
                    } else if !self.skip_flat_push_grow.get() {
                        if release_result {
                            let tmp = names.fresh("_stmt");
                            out.push_str(&format!(
                                "    zz_value {tmp} = {val};\n    (void){tmp};\n    zz_release(&{tmp});\n"
                            ));
                        } else {
                            out.push_str(&format!("    (void)({val});\n"));
                        }
                    }
                } else if !is_leaf_expr(e) {
                    // Statement-position `if/else` discards its temp:
                    // lower it void so arm pushes take the in-place path
                    // (see the `If` arm — the condition stays non-void).
                    // Function/branch tails return above via `is_tail`.
                    let void_if = matches!(e, Expr::If { .. });
                    let saved_void = *self.void_context.borrow();
                    if void_if {
                        *self.void_context.borrow_mut() = true;
                    }
                    let expr_tmp = self.emit_expr_stateful(e, names, out);
                    // Statement-position `match` discards its result temp,
                    // but `_mresult` holds a `zz_clone` of the arm value that
                    // keeps the matched container non-unique across loop
                    // iterations. Release it now so subsequent in-place
                    // mutations (e.g. `row.push(v)` after `match ... {
                    // .ok(v) => { row.push(v); row } }`) take the fast path.
                    // Without this, `zz_vec_append` sees refs > 1 and skips
                    // the push, dropping elements (matrix_mul native SIGABRT).
                    if matches!(e, Expr::Match { .. }) {
                        out.push_str(&format!(
                            "    zz_release(&{expr_tmp});\n    {expr_tmp} = zz_unit();\n"
                        ));
                    }
                    if void_if {
                        *self.void_context.borrow_mut() = saved_void;
                    }
                }
            }
            Stmt::Return { value, .. } => match value {
                Some(v) => {
                    // Copy `self` back to the caller's storage so mutations
                    // made inside an impl method persist to the receiver
                    // (`c.inc()` mutating `c`). Emitted before the return so
                    // the write-back always runs, even on early returns.
                    if let Some(ref lvalue) = self.impl_self_lvalue.borrow().as_ref() {
                        out.push_str(&format!("    *self = {lvalue};\n"));
                    }
                    let val = self.return_value(v, names, out);
                    self.emit_atomic_unlocks(out);
                    out.push_str(&format!("    return {val};\n"));
                }
                None => {
                    if let Some(ref lvalue) = self.impl_self_lvalue.borrow().as_ref() {
                        out.push_str(&format!("    *self = {lvalue};\n"));
                    }
                    self.emit_atomic_unlocks(out);
                    out.push_str(&format!("    return {};\n", self.ret_unit()));
                }
            },
            Stmt::For {
                vars,
                iter,
                body,
                span,
                ..
            } => {
                self.loop_depth.set(self.loop_depth.get() + 1);
                self.loop_scope_depth.set(self.loop_scope_depth.get() + 1);
                names.current_loop_depth += 1;
                self.emit_for(vars, iter, body, *span, names, out);
                names.current_loop_depth -= 1;
                self.loop_scope_depth.set(self.loop_scope_depth.get() - 1);
                self.loop_depth.set(self.loop_depth.get() - 1);
            }
            Stmt::Break { .. } => out.push_str("    break;\n"),
            Stmt::Continue { .. } => out.push_str("    continue;\n"),
            Stmt::Defer { expr, .. } => {
                // `defer <expr>`: register the deferred expression with the
                // function's LIFO runner. The expression text (incl. any temp
                // setup it needs) is built now but emitted only at function
                // exit, so the deferred side effect runs in reverse order and
                // re-reads the live values at that point. Drop
                // literal-length knowledge first: a `len(arr)` fold baked
                // now would read stale past later reassignment (#350).
                names.clear_array_lens();
                let mut scratch = String::new();
                let val = self.emit_expr(expr, names, &mut scratch);
                let val = box_scalar_operand(expr, names, &val);
                let mut slots = self.defer_slots.borrow_mut();
                // Prefix the snippet with whatever setup `emit_block` would
                // have emitted inline (scratch holds the temp declarations).
                let snippet = if scratch.trim().is_empty() {
                    format!("(void)({val});")
                } else {
                    format!("{scratch}        (void)({val});")
                };
                let idx = slots.len();
                slots.push(snippet);
                drop(slots);
                out.push_str(&format!("    __defers[__defer_n++] = {idx};\n"));
            }
            Stmt::Destructure { pat, value, .. } => {
                // Tuples are runtime arrays: evaluate the RHS once into a
                // temp, then extract each element by index and bind it with
                // the shared pattern binder (green-aware, like match arms).
                // Previously this statement was skipped entirely, so
                // destructured values printed empty on native.
                let rhs = self.emit_expr(value, names, out);
                let tmp = names.fresh("__dtup");
                out.push_str(&format!("    zz_value {tmp} = {rhs};\n"));
                // Destructured bindings reuse ZZ names in the same scope:
                // any literal association for them is stale (plus the RHS
                // temp is not a literal at all).
                names.clear_array_lens();
                self.emit_destructure_pat(pat, &tmp, names, out);
            }
            Stmt::Func { .. }
            | Stmt::Struct { .. }
            | Stmt::TypeAlias { .. }
            | Stmt::Enum { .. }
            | Stmt::Impl { .. }
            | Stmt::Trait { .. }
            | Stmt::Import { .. } => {}
            Stmt::Atomic { body, .. } => {
                // D3: execute the body while holding the global state lock
                // (all stripes, index order). D8: only lock when concurrency
                // is reachable.
                if self.needs_state_lock() {
                    out.push_str("    zz_state_global_lock();\n");
                    self.atomic_depth.set(self.atomic_depth.get() + 1);
                }
                for s in &body.stmts {
                    self.emit_stmt(s, names, out, false);
                }
                // Decrement/undo the entry-side increment above. Gate on
                // `atomic_depth > 0` (not `needs_state_lock()`): a `return`
                // inside the body already emitted the matching unlock(s) and
                // reset `atomic_depth` to zero, so the post-body unlock is
                // unreachable and must not be emitted again.
                if self.atomic_depth.get() > 0 {
                    self.atomic_depth.set(self.atomic_depth.get() - 1);
                    out.push_str("    zz_state_global_unlock();\n");
                }
            }
            // Top-level only: emitted in the preamble by `Lowerer::lower`.
            Stmt::ExternBlock { .. } | Stmt::Link { .. } => {}
        }
    }

    /// Ensure `cid` (a `zz_value` known to hold a string) is an exclusively
    /// owned mutable builder, preserving any existing content.
    ///
    /// A frozen unique string is retagged mutable in place (no copy); an
    /// interned literal or a shared string is copied into a fresh mutable
    /// buffer so subsequent append paths can grow in place. This is the
    /// conversion the loop accumulator fast paths use before appending.
    fn emit_ensure_mutable(out: &mut String, cid: &str) {
        out.push_str(&format!(
            "    if ({cid}.tag == ZZ_STR) {{\n\
             if ({cid}.s->refs == 1 && !{cid}.s->interned) {{\n\
                 {cid}.s->mutable = 1;\n\
                 {cid}.tag = ZZ_MUTABLE_STR;\n\
             }} else {{\n\
                 zz_value _old = {cid};\n\
                 {cid} = zz_str_new_mut(_old.s->len);\n\
                 zz_str_append_mut_str(&{cid}, _old);\n\
                 zz_release(&_old);\n\
             }}\n\
             }}\n"
        ));
    }

    /// Bind a destructuring pattern to a temp holding the tuple value.
    /// Tuples are runtime arrays, so element `i` is `zz_index_get(src,
    /// zz_int(i))`. Bindings reuse the shared pattern binder (green-aware);
    /// wildcards bind nothing. Literal/variant/or patterns cannot appear
    /// here from the parser (only flat bindings/wildcards); anything else
    /// is skipped without binding, matching the VM's Pop behavior.
    ///
    /// String-accumulator fast path (`s = s + t1 + t2 + ...`).
    ///
    /// Flattens a left- (or right-) nested `+` chain whose leftmost leaf
    /// is the target itself into sequential in-place appends. Each term
    /// appends with amortized O(1) growth (2x `str_grow`) instead of
    /// allocating one full-size temporary per `+` (O(N^2) copies and
    /// GB-scale transient garbage on 20k-iteration builds).
    ///
    /// Admissible terms (anything else bails to the generic path):
    /// - `Str` literals → `zz_str_append_lit` (no temp at all).
    /// - string-typed `Ident`/`Path` locals → `zz_str_append_str`
    ///   borrowing the source (no clone bump, no release needed).
    /// - `str(x)` conversions → emitted into an owned temp, appended,
    ///   then `zz_release`d (heap path) or no-op released (arena SSO).
    ///
    /// Self-append (`s = s + s`) clones through a temp so `str_grow`'s
    /// realloc cannot free the source out from under the copy.
    /// Green closures bail (a suspend must never observe the
    /// half-appended buffer through the slot).
    pub(crate) fn try_emit_str_append_chain(
        &self,
        tname: &str,
        value: &Expr,
        names: &mut NameCtx,
        out: &mut String,
    ) -> bool {
        if self.green_active() {
            return false;
        }
        // Scalar targets store raw C values, not zz_values.
        let target_is_scalar = names
            .lookup_type(tname)
            .map(|t| matches!(t, "int64_t" | "double" | "bool"))
            .unwrap_or(false);
        if target_is_scalar {
            return false;
        }
        let cid = match names.lookup(tname).map(str::to_string) {
            Some(c) => c,
            None => return false,
        };
        // Flatten the `+` chain left-to-right.
        fn flatten<'a>(e: &'a Expr, terms: &mut Vec<&'a Expr>) {
            if let Expr::Binary {
                op: zz_frontend::ast::BinOp::Add,
                left,
                right,
                ..
            } = e
            {
                flatten(left, terms);
                flatten(right, terms);
            } else {
                terms.push(e);
            }
        }
        // The RHS must itself be a `+` (single non-Add RHS like `s = t`
        // is a plain copy, not an append).
        if !matches!(
            value,
            Expr::Binary {
                op: zz_frontend::ast::BinOp::Add,
                ..
            }
        ) {
            return false;
        }
        let mut terms = Vec::new();
        flatten(value, &mut terms);
        if terms.len() < 2 {
            return false;
        }
        // Prepend: `s = "lit" + s` — literal on left, target on right.
        // Uses zz_str_prepend_mut_lit (memmove + copy) instead of
        // zz_binop_cat(lit, s) which allocates a fresh buffer per iteration
        // because the interned literal can't mutate in place.
        if terms.len() >= 2
            && matches!(terms[0], Expr::Str { .. })
            && matches!(terms.last(), Some(Expr::Ident { name, .. }) if name == tname)
        {
            let mut lit_parts = String::new();
            for term in &terms[..terms.len() - 1] {
                if let Expr::Str { value: lit, .. } = term {
                    lit_parts.push_str(lit);
                } else {
                    return false; // non-literal in prepend position
                }
            }
            let lit_c = Self::emit_str_literal_plain(&lit_parts);
            let lit_text = extract_c_literal(&lit_c).to_string();
            let lit_len = lit_parts.len();
            let inline = self.loop_depth.get() >= 1;
            if inline {
                Self::emit_ensure_mutable(out, &cid);
            }
            out.push_str(&format!(
                "    zz_str_prepend_mut_lit(&{cid}, {}, {});\n",
                lit_text, lit_len
            ));
            if inline {
                out.push_str(&format!("    {cid} = zz_str_freeze({cid});\n"));
            }
            return true;
        }
        // Leftmost leaf must be the target itself (append: `s = s + rhs`)
        match terms[0] {
            Expr::Ident { name, .. } if name == tname => {}
            _ => return false,
        }
        // Gate every appended term before emitting anything (all-or-nothing
        // so we never leave a half-appended buffer on bail).
        enum Term<'a> {
            Lit(String),
            Borrow(String),
            StrCall(&'a Expr),
            /// `str(x)` of a raw scalar int/bool: append the formatted
            /// value directly (C type, raw C text). No temp, no release.
            AppendScalar(&'static str, String),
            /// A raw `double`: append its canonical rendering directly.
            AppendDouble(String),
        }
        let mut plan: Vec<Term> = Vec::with_capacity(terms.len() - 1);
        for term in &terms[1..] {
            match term {
                Expr::Str { value: lit, .. } => {
                    let lit_c = Self::emit_str_literal_plain(lit);
                    plan.push(Term::Lit(extract_c_literal(&lit_c).to_string()));
                }
                Expr::Ident { name: rname, .. } => {
                    if rname == tname {
                        // Self-append: clone through a temp (see above).
                        plan.push(Term::StrCall(term));
                        continue;
                    }
                    let rhs_scalar = names
                        .lookup_type(rname)
                        .map(|t| matches!(t, "int64_t" | "double" | "bool"))
                        .unwrap_or(false);
                    if rhs_scalar {
                        return false;
                    }
                    // Must be a known string local; unknown types bail
                    // rather than emitting a mistyped C call.
                    let is_str = self.is_string_expr(term, names);
                    if !is_str {
                        return false;
                    }
                    match names.lookup(rname).map(str::to_string) {
                        Some(rcid) => plan.push(Term::Borrow(rcid)),
                        None => return false,
                    }
                }
                Expr::Path { parts, .. } => {
                    let joined = parts.join(".");
                    let rhs_scalar = names
                        .lookup_type(&joined)
                        .map(|t| matches!(t, "int64_t" | "double" | "bool"))
                        .unwrap_or(false);
                    if rhs_scalar {
                        return false;
                    }
                    let is_str = self.is_string_expr(term, names);
                    if !is_str {
                        return false;
                    }
                    match names.lookup(&joined).map(str::to_string) {
                        Some(rcid) => plan.push(Term::Borrow(rcid)),
                        None => return false,
                    }
                }
                Expr::Fmt { parts, .. } => {
                    // Expand the f-string parts directly into the append
                    // plan when every embedded expression is a plain scalar
                    // (int/bool/double) with no format spec. This drops the
                    // per-f-string `__fmtN` builder *and* the per-part
                    // `zz_to_str` allocation — the dominant cost in
                    // `row = row + "{x} {y} {z} "` pixel loops.
                    let mut expanded: Vec<Term> = Vec::with_capacity(parts.len());
                    let mut all_scalar = true;
                    for part in parts {
                        match part {
                            FmtPart::Text(t) => {
                                // NUL-bearing text cannot ride the inline
                                // `sizeof(literal)` path; keep the generic
                                // f-string lowering for those (rare).
                                if t.contains('\0') {
                                    all_scalar = false;
                                    break;
                                }
                                let lit_c = Self::emit_str_literal_plain(t);
                                expanded.push(Term::Lit(extract_c_literal(&lit_c).to_string()));
                            }
                            FmtPart::Expr(inner, None) => match scalar_operand_type(inner, names) {
                                Some("int64_t") | Some("bool") => {
                                    match scalar_operand_c(inner, names) {
                                        Some(raw) => {
                                            let t = if scalar_operand_type(inner, names)
                                                == Some("bool")
                                            {
                                                "bool"
                                            } else {
                                                "int64_t"
                                            };
                                            expanded.push(Term::AppendScalar(t, raw));
                                        }
                                        None => {
                                            all_scalar = false;
                                            break;
                                        }
                                    }
                                }
                                Some("double") => match scalar_operand_c(inner, names) {
                                    Some(raw) => expanded.push(Term::AppendDouble(raw)),
                                    None => {
                                        all_scalar = false;
                                        break;
                                    }
                                },
                                _ => {
                                    all_scalar = false;
                                    break;
                                }
                            },
                            FmtPart::Expr(_, Some(_)) => {
                                all_scalar = false;
                                break;
                            }
                        }
                    }
                    if all_scalar {
                        plan.extend(expanded);
                    } else {
                        // Fall back to lowering the whole f-string into an
                        // owned builder, appended and then dropped.
                        plan.push(Term::StrCall(term));
                    }
                }
                Expr::Call {
                    callee,
                    args,
                    named,
                    ..
                } => {
                    // Fast path: `str(x)` of a raw scalar int/bool
                    // appends the formatted value directly — no temp
                    // `zz_value`, no arena staging, no release. Only
                    // single positional args (named args keep the
                    // generic path); other string calls (e.g. `chr`)
                    // must NOT take this path (different semantics).
                    if named.is_empty() {
                        if let [arg] = args.as_slice() {
                            if matches!(
                                callee.as_ref(),
                                Expr::Ident { name, .. } if name == "str" || name == "std.str"
                            ) {
                                if let Some(t) = scalar_operand_type(arg, names) {
                                    if t == "int64_t" || t == "bool" {
                                        if let Some(raw) = scalar_operand_c(arg, names) {
                                            plan.push(Term::AppendScalar(t, raw));
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Only string-producing calls (today: str()
                    // conversions). Other calls may return non-strings,
                    // which append_str would silently drop.
                    if !self.is_string_expr(term, names) {
                        return false;
                    }
                    plan.push(Term::StrCall(term));
                }
                _ => return false,
            }
        }
        // All terms admissible — emit left-to-right.
        // Inside a loop, convert the accumulator to a mutable builder once
        // and use inline grow+memcpy appends (O(1) amortized growth).
        // Outside a loop, fall back to zz_str_append_str/lit calls so
        // immutable ZZ_STR accumulators are handled correctly.
        let inline = self.loop_depth.get() >= 1;
        if inline {
            Self::emit_ensure_mutable(out, &cid);
        }
        for step in plan {
            match step {
                Term::Lit(inner) => {
                    if inline {
                        // Inline zz_str_append_lit: grow + memcpy + null-term.
                        // Guarded by ZZ_MUTABLE_STR tag (set by conversion
                        // above inside loops); outside loops this branch is
                        // never taken because inline is false.
                        out.push_str(&format!(
                            "    if ({cid}.tag == ZZ_MUTABLE_STR) {{ zz_str *_s = {cid}.s; size_t _ll = sizeof({inner}) - 1; size_t _need = _s->len + _ll; if (_s->cap < _need) {{ _s = str_grow(_s, _need); {cid}.s = _s; }} memcpy(zz_str_ptr(_s) + _s->len, {inner}, _ll); _s->len = _need; zz_str_ptr(_s)[_s->len] = '\\0'; }}\n"
                        ));
                    } else {
                        out.push_str(&format!(
                            "    zz_str_append_lit(&{cid}, {inner}, sizeof({inner}) - 1);\n"
                        ));
                    }
                }
                Term::Borrow(rcid) => {
                    if inline {
                        // Inline zz_str_append_str: grow + memcpy + null-term.
                        out.push_str(&format!(
                            "    if ({cid}.tag == ZZ_MUTABLE_STR) {{ zz_str *_rs = {rcid}.s; zz_str *_s = {cid}.s; size_t _ll = _s->len, _lb = _rs->len; size_t _need = _ll + _lb; if (_s->cap < _need) {{ _s = str_grow(_s, _need); {cid}.s = _s; }} memcpy(zz_str_ptr(_s) + _ll, zz_str_ptr(_rs), _lb); _s->len = _need; zz_str_ptr(_s)[_s->len] = '\\0'; }}\n"
                        ));
                    } else {
                        out.push_str(&format!("    zz_str_append_str(&{cid}, {rcid});\n"));
                    }
                }
                Term::AppendScalar(t, raw) => {
                    // `str(int)` / `str(bool)` in append position: format
                    // straight into the buffer (no temp, no release).
                    let helper = if t == "bool" {
                        "zz_str_append_bool"
                    } else {
                        "zz_str_append_int"
                    };
                    out.push_str(&format!("    {helper}(&{cid}, {raw});\n"));
                }
                Term::AppendDouble(raw) => {
                    // Canonical double rendering straight into the buffer.
                    out.push_str(&format!("    zz_str_append_double(&{cid}, {raw});\n"));
                }
                Term::StrCall(term) => {
                    // Self-append (`s = s + s`) arrives here as an Ident:
                    // clone first so grow cannot free the source. `str(x)`
                    // calls similarly produce an owned temp that must be
                    // released after the append. An `Expr::Fmt` term, however,
                    // lowers to `__fmtN` which already carries a
                    // `cleanup(zz_release)` (see `emit_expr`), so append it
                    // directly and let that cleanup drop it — a separate
                    // `{tmp}` + release would double-free the same string.
                    let is_fmt = matches!(term, Expr::Fmt { .. });
                    let val = self.emit_expr(term, names, out);
                    if is_fmt {
                        out.push_str(&format!("    zz_str_append_str(&{cid}, {val});\n"));
                    } else {
                        let tmp = names.fresh("_sapp");
                        out.push_str(&format!("    zz_value {tmp} = {val};\n"));
                        out.push_str(&format!("    zz_str_append_str(&{cid}, {tmp});\n"));
                        out.push_str(&format!("    zz_release(&{tmp});\n"));
                    }
                }
            }
        }
        // NOTE: no per-statement `zz_str_freeze` when `inline`. The mutable
        // tag persists across loop iterations, so `emit_ensure_mutable` on
        // the next append is a no-op (tag already ZZ_MUTABLE_STR). Reads of
        // a mutable ZZ_STR are well-formed — C runtime read functions accept
        // both ZZ_STR and ZZ_MUTABLE_STR. A freeze is only needed when the
        // accumulator escapes the loop (returned, stored globally, sent
        // across a thread boundary), which the generic store/return paths
        // handle via `zz_str_freeze` at the escape site.
        true
    }

    /// `s = "lit" + s` take for AOT: prepend `lit` into `s` in place via
    /// `zz_str_prepend_mut_lit` when `s` is uniquely owned (clone fallback
    /// when shared/interned). O(len) per prepend, O(n) total.
    /// Stack on entry: []. Stack on exit: [].
    pub(crate) fn try_emit_str_prepend_chain(
        &self,
        tname: &str,
        value: &Expr,
        names: &mut NameCtx,
        out: &mut String,
    ) -> bool {
        if self.green_active() {
            return false;
        }
        // Scalar targets store raw C values, not zz_values.
        let target_is_scalar = names
            .lookup_type(tname)
            .map(|t| matches!(t, "int64_t" | "double" | "bool"))
            .unwrap_or(false);
        if target_is_scalar {
            return false;
        }
        let cid = match names.lookup(tname).map(str::to_string) {
            Some(c) => c,
            None => return false,
        };
        // Must be `"lit" + s`: string literal on the left, target itself on
        // the right. `s = s + "lit"` (append) is handled by
        // `try_emit_str_append_chain`; `s = "x" + y` (y != s) is a plain
        // concat, not a self-prepend.
        let Expr::Binary {
            op: zz_frontend::ast::BinOp::Add,
            left,
            right,
            ..
        } = value
        else {
            return false;
        };
        let Expr::Str { value: lit, .. } = left.as_ref() else {
            return false;
        };
        let Expr::Ident { name: rname, .. } = right.as_ref() else {
            return false;
        };
        if rname != tname {
            return false;
        }
        // Both operands must be string-typed.
        if !matches!(self.ty_at(names, left.span()), Some(zz_checker::Type::Str)) {
            return false;
        }
        // Inside a loop, convert the accumulator to a mutable builder once so
        // every prepend is in-place memmove+copy. Outside a loop, fall back to
        // the generic zz_str_prepend_mut_lit which handles immutable strings
        // via its clone fallback.
        let inline = self.loop_depth.get() >= 1;
        if inline {
            Self::emit_ensure_mutable(out, &cid);
        }
        let lit_c = Self::emit_str_literal_plain(lit);
        let lit_c = extract_c_literal(&lit_c);
        out.push_str(&format!(
            "    zz_str_prepend_mut_lit(&{cid}, {lit_c}, sizeof({lit_c}) - 1);\n"
        ));
        true
    }

    pub(crate) fn emit_destructure_pat(
        &self,
        pat: &Pattern,
        src: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) {
        match pat {
            Pattern::Tuple { pats, .. } => {
                for (i, p) in pats.iter().enumerate() {
                    match p {
                        Pattern::Wildcard { .. } => {}
                        Pattern::Tuple { .. } => {
                            let e = names.fresh("__de");
                            let err = names.fresh("_dee");
                            out.push_str(&format!("    int {err} = 0;\n"));
                            out.push_str(&format!(
                                "    zz_value {e} = zz_index_get({src}, zz_int({i}), &{err});\n"
                            ));
                            self.emit_destructure_pat(p, &e, names, out);
                        }
                        Pattern::Binding { .. } => {
                            let e = names.fresh("__de");
                            let err = names.fresh("_dee");
                            out.push_str(&format!("    int {err} = 0;\n"));
                            out.push_str(&format!(
                                "    zz_value {e} = zz_index_get({src}, zz_int({i}), &{err});\n"
                            ));
                            self.emit_pattern_bind(p, &e, names, out);
                        }
                        // Literal/variant/or cannot appear here from the
                        // parser (only flat bindings/wildcards); skip
                        // without binding, matching the VM's Pop behavior.
                        // NOTE: emit_pattern_bind must NOT be used for
                        // variants here — it opens an if-block that only
                        // match-arm lowering closes.
                        _ => {}
                    }
                }
            }
            // Non-tuple root (unreachable from the parser, which always
            // wraps destructuring patterns in a tuple): bind directly.
            Pattern::Binding { .. } => {
                self.emit_pattern_bind(pat, src, names, out);
            }
            _ => {}
        }
    }

    /// C scalar type ("int64_t"/"double"/"bool") when `expr` lowers to a raw
    /// unboxed scalar value (no `zz_*` boxing). `None` for boxed/composite
    /// values. Used so a non-simple loop end bound like `len(a) - 1` gets
    /// boxed as `zz_int(...)` instead of being assigned raw to a `zz_value`
    /// slot (which breaks C compilation for `for i in 0..len(a) - 1`).
    fn end_expr_scalar_ctype(&self, expr: &Expr, names: &NameCtx) -> Option<&'static str> {
        match expr {
            Expr::Int { .. } => Some("int64_t"),
            Expr::Float { .. } => Some("double"),
            Expr::Bool { .. } => Some("bool"),
            Expr::Ident { name, .. } => names.lookup_type(name).and_then(|t| match t {
                "int64_t" => Some("int64_t"),
                "double" => Some("double"),
                "bool" => Some("bool"),
                _ => None,
            }),
            Expr::Path { parts, .. } => {
                let joined = parts.join(".");
                names.lookup_type(&joined).and_then(|t| match t {
                    "int64_t" => Some("int64_t"),
                    "double" => Some("double"),
                    "bool" => Some("bool"),
                    _ => None,
                })
            }
            Expr::Call { callee, args, .. } => {
                // `len(X)` always yields `int` regardless of `X`'s element
                // type, so it is a scalar `int64_t` end bound (covers
                // `for i in 0..len(a) - 1` where `a` is any array/vec).
                let is_len = matches!(
                    callee.as_ref(),
                    Expr::Ident { name, .. } if name == "len"
                );
                if is_len && args.len() == 1 {
                    Some("int64_t")
                } else {
                    None
                }
            }
            Expr::Unary {
                op: zz_frontend::ast::UnOp::Neg | zz_frontend::ast::UnOp::Pos,
                expr,
                ..
            } => self.end_expr_scalar_ctype(expr, names),
            Expr::Binary {
                left, right, op, ..
            } => {
                let l = self.end_expr_scalar_ctype(left, names)?;
                let r = self.end_expr_scalar_ctype(right, names)?;
                match op {
                    zz_frontend::ast::BinOp::Add
                    | zz_frontend::ast::BinOp::Sub
                    | zz_frontend::ast::BinOp::Mul
                    | zz_frontend::ast::BinOp::Div
                    | zz_frontend::ast::BinOp::Rem => {
                        if l == "int64_t" && r == "int64_t" {
                            Some("int64_t")
                        } else if l == "double" || r == "double" {
                            Some("double")
                        } else {
                            None
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub(crate) fn emit_for(
        &self,
        vars: &[zz_frontend::ast::Ident],
        iter: &Expr,
        body: &Block,
        span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
    ) {
        // Resolve the iteration bounds: `a..b` or `range(...)` builtin calls.
        // Returns (start_expr, end_expr) when statically int-rangeable.
        let bounds: Option<(Expr, Expr)> = match iter {
            Expr::Range { start, end, .. } => Some(((**start).clone(), (**end).clone())),
            Expr::Call { callee, args, .. } => {
                let is_range = matches!(
                    callee.as_ref(),
                    Expr::Ident { name, .. } if name == "range"
                );
                if is_range {
                    match args.len() {
                        // range(stop) == 0..stop
                        1 => Some((
                            Expr::Int {
                                value: 0,
                                span: zz_frontend::span::Span { start: 0, end: 0 },
                                node_id: zz_frontend::ast::NodeId::default(),
                            },
                            args[0].clone(),
                        )),
                        // range(start, stop)
                        2 => Some((args[0].clone(), args[1].clone())),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            _ => None,
        };

        if let Some((start_expr, end_expr)) = bounds {
            // Constant-fill fast path: `for _ in 0..N { arr = vec.push(arr, C) }`
            // on a flat scalar array appends N copies of a constant, which is
            // exactly a `memset` over the new tail. Rust's `vec![c; n]` lowers
            // to this natively, so without it a pure fill pays a compare, a
            // capacity branch, and a store per element (2M iterations for a
            // bool sieve table).
            if !self.green_active()
                && vars.len() == 1
                && body.stmts.len() == 1
                && matches!(&start_expr, Expr::Int { value: 0, .. })
            {
                if let Some((arr_name, arr_ctype, value)) =
                    flat_fill_target(&body.stmts[0], names, self)
                {
                    if let Some(byte) = fill_byte(value, &arr_ctype) {
                        if let (Some(cid), Some(len_cid), Some(cap_cid)) = (
                            names.lookup(&arr_name).map(str::to_string),
                            names.lookup(&format!("{arr_name}_len")).map(str::to_string),
                            names.lookup(&format!("{arr_name}_cap")).map(str::to_string),
                        ) {
                            let elem = arr_ctype.strip_suffix(" *").unwrap_or(&arr_ctype);
                            let n_raw = self.flat_index_expr(&end_expr, names, out);
                            let grow = if names.resolves_to_global(&arr_name) {
                                format!(
                                    "{cap_cid} = __new; {cid} = ({arr_ctype})realloc({cid}, (size_t)__new * sizeof({elem}));"
                                )
                            } else {
                                format!(
                                    "{cap_cid} = __new; {arr_ctype} __fill = ({arr_ctype})zz_arena_alloc(&_func_arena, (size_t)__new * sizeof({elem}), 8);\n        if (__old > 0) {{ memcpy(__fill, {cid}, (size_t)__old * sizeof({elem})); }}\n        {cid} = __fill;"
                                )
                            };
                            out.push_str(&format!(
                                "    {{ int64_t __n = {n}; if (__n > 0) {{ int64_t __old = {len}; int64_t __new = __old + __n;\n      if (__new > {cap}) {{ if ((uint64_t)__new > SIZE_MAX / sizeof({elem})) {{ fprintf(stderr, \"zz error: array capacity overflow\\n\"); exit(1); }} {grow} }}\n      memset({cid} + __old, {byte}, (size_t)__n * sizeof({elem}));\n      {len} = __new; }} }}\n",
                                n = n_raw,
                                len = len_cid,
                                cap = cap_cid,
                                cid = cid,
                                elem = elem,
                                grow = grow,
                                byte = byte,
                            ));
                            // The fill never reads the loop variable, so the
                            // loop (and its sub-arena) is not emitted at all.
                            return;
                        }
                    }
                }
            }
            // Loop-scoped sub-arena: loops whose body contains non-escaping
            // allocations get their own arena so the per-iteration reset can
            // reuse the buffer without touching objects an enclosing scope or
            // an outer loop iteration may have placed on the function arena.
            // Skipped in green closures: stack arenas cannot survive a
            // suspend (heap-only there).
            // The declaration/init is emitted lazily below: the body is
            // emitted first and the arena scaffolding only kept when the body
            // actually allocates into it. Tight loops whose allocations were
            // optimized away (flat pushes, raw stores) would otherwise pay a
            // per-iteration `zz_arena_reset` over the class table for nothing
            // — 2M of those dominate a fill loop.
            let arena_decl_at = out.len();
            let loop_arena: Option<(String, usize)> =
                if !self.green_active() && self.escape.loop_spans.contains(&span) {
                    let ac = names.bump_counter();
                    let name = format!("_loop_arena{ac}");
                    // Estimate per-iteration allocation size to pre-size the arena.
                    // Count allocating expressions in the body × 128 bytes each.
                    let alloc_count = count_allocating_exprs(body);
                    let arena_size = (alloc_count * 128).max(65536);
                    Some((name, arena_size))
                } else {
                    None
                };
            // Check if end is an unboxed scalar variable (for fast path)
            let end_is_scalar = match &end_expr {
                Expr::Ident { name, .. } => names
                    .lookup_type(name)
                    .is_some_and(|t| t == "int64_t" || t == "double" || t == "bool"),
                Expr::Path { parts, .. } => {
                    let joined = parts.join(".");
                    names
                        .lookup_type(&joined)
                        .is_some_and(|t| t == "int64_t" || t == "double" || t == "bool")
                }
                // Literal bounds are scalar too — they lower to unboxed
                // int64_t/float C values with no zz_value wrapping.
                Expr::Int { .. } | Expr::Float { .. } => true,
                // `len(arr)` where `arr` is a flat scalar array folds to the
                // raw length counter (`zz_int({arr}_len)`), so it unboxes to
                // a plain int64_t. Enables the unboxed loop path for
                // `for i in 0..len(arr)`.
                Expr::Call { callee, args, .. } => {
                    let is_len = matches!(
                        callee.as_ref(),
                        Expr::Ident { name, .. } if name == "len"
                    );
                    is_len
                        && args.len() == 1
                        && match &args[0] {
                            Expr::Ident { name: arr_name, .. } => {
                                names.lookup_type(arr_name).is_some_and(|t| {
                                    t == "int64_t *" || t == "double *" || t == "bool *"
                                })
                            }
                            _ => false,
                        }
                }
                _ => false,
            };

            let sv = self.emit_expr(&start_expr, names, out);
            let ev = self.emit_expr(&end_expr, names, out);
            let v = &vars[0].name;
            let green = self.green_active();

            // Pointer arithmetic optimization for flat array stores:
            // `for k in 0..n { arr[k] = val }` → `T *ptr = arr; for (...) { *ptr++ = val; }`
            // Lets clang vectorize stores with SIMD. Only fires when the body
            // is a single flat array index store with the loop var as index.
            let ptr_store: Option<(String, String)> = if !green && body.stmts.len() == 1 {
                if let Stmt::Assign {
                    target: Expr::Index { obj, index, .. },
                    ..
                } = &body.stmts[0]
                {
                    if let Expr::Ident { name: idx_name, .. } = index.as_ref() {
                        if idx_name == v.as_str() {
                            if let Expr::Ident { name: arr_name, .. } = obj.as_ref() {
                                if let Some(ctype) = names.lookup_type(arr_name) {
                                    if ctype == "bool *"
                                        || ctype == "int64_t *"
                                        || ctype == "double *"
                                    {
                                        let arr_cid = names.lookup(arr_name).map(str::to_string);
                                        let elem_ctype =
                                            ctype.strip_suffix(" *").unwrap_or(ctype).to_string();
                                        arr_cid.map(|c| (c, elem_ctype))
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            // Green closures: the loop variable lives in a frame cell
            // (a resume may land inside the body). Plain path keeps the
            // unboxed stack local.
            let cid: String = if green {
                let (ptr, deref, n) = self.green_cell(names, "int64_t", true, out, None);
                names.enter_cell(v, &ptr, &deref, "int64_t", n);
                deref
            } else {
                let cid = names.enter(v);
                // Update the type in NameCtx to int64_t since the loop variable is unboxed
                if let Some(vec) = names.stack.get_mut(v) {
                    if let Some((_, existing_ty)) = vec.last_mut() {
                        *existing_ty = "int64_t".to_string();
                    }
                }
                cid
            };
            // Non-negative flow fact for the flat-index fast path: an
            // ascending loop starting at a non-negative value can never make
            // its counter negative (checked before the body is emitted, so
            // the body's index expressions see it).
            let start_nonneg = self.is_nonneg_expr(&start_expr, names);
            names.set_nonneg_name(v, start_nonneg);

            // The VM re-binds the loop variable on every iteration, so a body
            // assignment writes a per-iteration copy, not the iteration state.
            // A captured loop variable already gets a per-iteration cell
            // below; otherwise a direct write must not drive the C counter.
            let loop_var_written = !names.capture_set.contains(v) && block_assigns_ident(body, v);

            // Pointer arithmetic optimization for flat array READS:
            // `for i in 0..len(arr) { ... arr[i] ... }` → `T *ptr = arr;
            // for (...) { *ptr; ptr += 1 }`. Lets clang vectorize reads
            // with SIMD. Only fires when the array is a flat scalar buffer,
            // the loop var is not written or shadowed in the body, and the
            // body does not mutate or alias the array.
            let read_ptr: Option<(String, String, String, String)> = if !green
                && !loop_var_written
                && !block_declares_ident(body, v)
                && !names.resolves_to_global(v)
            {
                if let Expr::Call { callee, args, .. } = &end_expr {
                    if let Expr::Ident {
                        name: callee_name, ..
                    } = callee.as_ref()
                    {
                        if callee_name == "len" && args.len() == 1 {
                            if let Expr::Ident { name: arr_name, .. } = &args[0] {
                                if let Some(ctype) = names.lookup_type(arr_name) {
                                    if ctype == "bool *"
                                        || ctype == "int64_t *"
                                        || ctype == "double *"
                                    {
                                        if !names.resolves_to_global(arr_name)
                                            && !block_mutates_or_aliases_ident(body, arr_name)
                                        {
                                            let arr_cid = names
                                                .lookup(arr_name)
                                                .map(str::to_string)
                                                .unwrap_or_else(|| arr_name.clone());
                                            let elem_ctype = ctype
                                                .strip_suffix(" *")
                                                .unwrap_or(ctype)
                                                .to_string();
                                            let ptr_name = names.fresh("_ptr");
                                            Some((arr_cid, ptr_name, elem_ctype, v.clone()))
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            // Captured upper bound of a scalar-terminated loop, recorded into
            // the body scope for bounds-check elimination (see
            // `set_loop_bound`). Stays `None` for boxed/non-scalar ends.
            let mut for_loop_bound: Option<String> = None;
            // Fast path: if end is an unboxed scalar, use unboxed C loop variables
            if end_is_scalar {
                // Determine the actual unboxed value.
                // Scalar-typed ends (plain local, param, or captured raw
                // cell) are already unboxed — use as-is and NEVER append
                // `.i`: a raw cell deref like `((*(int64_t*)env[i]))` is an
                // int, not a struct (appending `.i` breaks C compilation
                // for loops over captured int bounds, green or plain).
                let is_simple_ident = |s: &str| -> bool {
                    !s.is_empty()
                        && s.chars().all(|c| c.is_alphanumeric() || c == '_')
                        && !s.starts_with("zz_")
                };

                let end_is_ident_scalar = end_is_scalar;
                let ev_unboxed = if end_is_ident_scalar {
                    if (ev.starts_with("zz_int(")
                        || ev.starts_with("zz_float(")
                        || ev.starts_with("zz_bool("))
                        && ev.ends_with(')')
                    {
                        // Redundant boxing around a scalar (some passes add
                        // it): strip to the inner expression. NOTE: prefix
                        // lengths differ (`zz_float(` is 9 chars), so match
                        // each prefix explicitly instead of slicing [7..].
                        ["zz_int(", "zz_float(", "zz_bool("]
                            .iter()
                            .find_map(|p| ev.strip_prefix(p).and_then(|s| s.strip_suffix(')')))
                            .unwrap_or(&ev)
                            .to_string()
                    } else {
                        ev.clone()
                    }
                } else if is_simple_ident(&ev) {
                    // ev is a simple identifier (like v0), it's already unboxed
                    ev.clone()
                } else if ev.starts_with("zz_int(")
                    || ev.starts_with("zz_float(")
                    || ev.starts_with("zz_bool(")
                {
                    // Already a boxing call, extract the inner expression
                    // e.g., "zz_int(v0)" -> "v0"
                    let inner = &ev[7..ev.len() - 1];
                    inner.to_string()
                } else {
                    // Some other expression, unbox it
                    format!("({ev}).i")
                };
                if !green && !loop_var_written {
                    for_loop_bound = Some(ev_unboxed.clone());
                    // Record array length for bounds-check elimination:
                    // `for i in 0..len(arr)` means `arr[i]` is provably in
                    // bounds because `i < len(arr)`. Record the loop end as
                    // the static bound so `zz_flat_index` can be elided.
                    if let Expr::Call { callee, args, .. } = &end_expr {
                        if let Expr::Ident {
                            name: callee_name, ..
                        } = callee.as_ref()
                        {
                            if callee_name == "len" && args.len() == 1 {
                                if let Expr::Ident { name: arr_name, .. } = &args[0] {
                                    names
                                        .array_len_exprs
                                        .insert(arr_name.clone(), ev_unboxed.clone());
                                }
                            }
                        }
                    }
                }

                // For start, similar logic: scalar-typed starts are already
                // unboxed (same raw-deref rule as the end bound above).
                let start_name_opt: Option<String> = match &start_expr {
                    Expr::Ident { name, .. } => Some(name.clone()),
                    Expr::Path { parts, .. } => Some(parts.join(".")),
                    _ => None,
                };
                let start_is_scalar = start_name_opt
                    .as_ref()
                    .and_then(|n| names.lookup_type(n))
                    .map(|t| t == "int64_t" || t == "double" || t == "bool")
                    .unwrap_or(false);
                let sv_unboxed = if start_is_scalar {
                    if (sv.starts_with("zz_int(")
                        || sv.starts_with("zz_float(")
                        || sv.starts_with("zz_bool("))
                        && sv.ends_with(')')
                    {
                        // Same prefix-length discipline as the end bound.
                        ["zz_int(", "zz_float(", "zz_bool("]
                            .iter()
                            .find_map(|p| sv.strip_prefix(p).and_then(|s| s.strip_suffix(')')))
                            .unwrap_or(&sv)
                            .to_string()
                    } else {
                        sv.clone()
                    }
                } else if sv.starts_with("zz_int(") {
                    // Literal like zz_int(0) -> extract the literal
                    let inner = &sv[7..sv.len() - 1];
                    inner.to_string()
                } else if is_simple_ident(&sv) {
                    // Simple identifier, already unboxed
                    sv.clone()
                } else {
                    // For other expressions, assume they need unboxing
                    format!("({sv}).i")
                };

                // Hidden induction variable used when the body assigns the
                // loop variable: the counter stays private to the loop and the
                // binding is re-created per iteration (VM semantics). Green
                // loops drive a frame cell, so the counter is a fresh cell.
                let counter: Option<String> = if loop_var_written {
                    Some(if green {
                        let (_, deref, _) = self.green_cell(names, "int64_t", true, out, None);
                        deref
                    } else {
                        names.fresh("_lf")
                    })
                } else {
                    None
                };
                let ind: &str = counter.as_deref().unwrap_or(&cid);

                let s = if green {
                    // Resume-safety: the end bound is re-read every
                    // iteration, including iterations after a resume jumped
                    // over the bound's evaluation. A non-literal bound
                    // (variable, temp, call result) would read a dead C
                    // stack slot — indeterminate trip count (silent hangs /
                    // early exits under O3). Spill it into a frame cell once
                    // at loop entry. Only pure literals stay inline (a
                    // `zz_int(...)` wrapper around a temp is NOT a literal).
                    let end_ref: String = ["zz_int(", "zz_float(", "zz_bool("]
                        .iter()
                        .find_map(|p| {
                            if ev.starts_with(p) && ev.ends_with(')') {
                                let inner = &ev[p.len()..ev.len() - 1];
                                let numeric = !inner.is_empty()
                                    && inner.chars().all(|c| {
                                        c.is_ascii_digit()
                                            || c == '.'
                                            || c == '-'
                                            || c == '+'
                                            || c == 'e'
                                            || c == 'E'
                                    });
                                if numeric || inner == "true" || inner == "false" {
                                    Some(ev_unboxed.clone())
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        })
                        .unwrap_or_else(|| {
                            let end_name_opt: Option<String> = match &end_expr {
                                Expr::Ident { name, .. } => Some(name.clone()),
                                Expr::Path { parts, .. } => Some(parts.join(".")),
                                _ => None,
                            };
                            let end_ctype: String = end_name_opt
                                .as_ref()
                                .and_then(|n| names.lookup_type(n))
                                .filter(|t| *t == "int64_t" || *t == "double" || *t == "bool")
                                .unwrap_or("int64_t")
                                .to_string();
                            let (_, ederef, _) = self.green_cell(
                                names,
                                &end_ctype,
                                false,
                                out,
                                Some("_green_arena"),
                            );
                            out.push_str(&format!("    {ederef} = {ev_unboxed};\n"));
                            ederef
                        });
                    // Green loops never use the flat-array `ptr` walk
                    // (`ptr_store` is `None` for green, see line 2097), so
                    // the increment never touches `ptr`.
                    format!("for ({ind} = {sv_unboxed}; {ind} < {end_ref}; {ind}++) {{\n")
                } else {
                    let ptr_incr = if let Some((
                        ref _arr_cid,
                        ref _ptr_name,
                        ref _elem_ctype,
                        ref _idx_name,
                    )) = read_ptr
                    {
                        format!(", {} += 1", _ptr_name)
                    } else {
                        String::new()
                    };
                    if let Some((ref _arr_cid, ref _elem_ctype)) = ptr_store {
                        format!(
                            "for (int64_t {ind} = {sv_unboxed}; {ind} < {ev_unboxed}; {ind}++, ptr += 1) {{\n"
                        )
                    } else {
                        format!(
                            "for (int64_t {ind} = {sv_unboxed}; {ind} < {ev_unboxed}; {ind}++{ptr_incr}) {{\n"
                        )
                    }
                };
                // Loop bound for bounds-check elimination is recorded once the
                // body scope opens (below), so it retires with the loop and
                // outer bounds survive nested loops.
                // Pointer setup for flat array store optimization:
                // `T *restrict ptr = arr;` before the loop lets clang vectorize stores.
                if let Some((ref arr_cid, ref elem_ctype)) = ptr_store {
                    out.push_str(&format!("    {elem_ctype} *restrict ptr = {arr_cid};\n"));
                }
                // Pointer setup for flat array READ optimization:
                // `T *restrict ptr = arr;` before the loop lets clang vectorize reads.
                if let Some((ref arr_cid, ref ptr_name, ref elem_ctype, ref _idx_name)) = read_ptr {
                    out.push_str(&format!(
                        "    {elem_ctype} *restrict {ptr_name} = {arr_cid};\n"
                    ));
                }
                // Pre-reserve capacity for counted flat push loops:
                // `for i in 0..N { arr.push(i) }` grows `arr` to capacity N
                // once before the loop, removing the per-iteration grow
                // guard (the main optimization barrier). Works for literal
                // bounds (`0..1000000`) and const bounds (`0..N` where N is
                // `const N = 1000000`).
                let loop_n: Option<i64> = match &end_expr {
                    Expr::Int { value, .. } => Some(*value),
                    Expr::Ident { name, .. } => find_const_value(self.tp.stmts(), name),
                    _ => None,
                };
                if let Some(n) = loop_n {
                    if n > 0 && vars.len() == 1 {
                        let _loop_var = &vars[0].name;
                        if let Some(Stmt::Expr(call)) = body.stmts.first() {
                            if body.stmts.len() == 1 {
                                if let Expr::Call { callee, args, .. } = call {
                                    if let Some((arr_name, arr_ctype)) =
                                        flat_push_receiver(callee, args, _loop_var, names, self)
                                    {
                                        let len_cid =
                                            names.lookup_or_name(&format!("{}_len", arr_name));
                                        let cap_cid =
                                            names.lookup_or_name(&format!("{}_cap", arr_name));
                                        let cid = names
                                            .lookup(&arr_name)
                                            .map(str::to_string)
                                            .unwrap_or_else(|| arr_name.clone());
                                        let is_global = names.resolves_to_global(&arr_name);
                                        // arr_ctype is the pointer type (e.g.
                                        // "int64_t *" or "zz_struct_Pt *").
                                        // Strip the trailing " *" to get the
                                        // element C type for sizeof/cast.
                                        let elem_ctype =
                                            arr_ctype.strip_suffix(" *").unwrap_or(&arr_ctype);
                                        let pre_reserve = if is_global {
                                            format!(
                                                "    if ({cap} < {n}) {{ {cap} = {n}; {cid} = ({elem_ctype}*)realloc({cid}, (size_t){n} * sizeof({elem_ctype})); }}\n",
                                                cap = cap_cid,
                                                n = n,
                                                cid = cid,
                                                elem_ctype = elem_ctype
                                            )
                                        } else {
                                            format!(
                                                "    if ({cap} < {n}) {{ {cap} = {n}; {ctype} __flat_pre = ({elem_ctype}*)zz_arena_alloc(&_func_arena, (size_t){n} * sizeof({elem_ctype}), 8);\n      if ({len} > 0) {{ memcpy(__flat_pre, {cid}, (size_t){len} * sizeof({elem_ctype})); }}\n      {cid} = __flat_pre; }}\n",
                                                cap = cap_cid,
                                                n = n,
                                                len = len_cid,
                                                cid = cid,
                                                ctype = arr_ctype,
                                                elem_ctype = elem_ctype
                                            )
                                        };
                                        out.push_str(&pre_reserve);
                                        self.skip_flat_push_grow.set(true);
                                    } else if let Some(arr_name) =
                                        boxed_push_receiver(callee, args, names)
                                    {
                                        // Boxed (`zz_value`) array pushed once per
                                        // iteration: reserve N slots up front so the
                                        // per-iteration realloc in zz_array_push
                                        // never fires (a no-op when the array is
                                        // not uniquely owned — err is ignored).
                                        if let Some(cid) =
                                            names.lookup(&arr_name).map(str::to_string)
                                        {
                                            out.push_str(&format!(
                                                "    {{ int _res_err = 0; zz_array_reserve({cid}, (size_t){n}, &_res_err); }}\n"
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Dict pre-size for counted loops:
                    // `for i in 0..N { d[key] = value }` where d is a dict.
                    // Pre-size dict to N entries to avoid incremental growth
                    // (dict_lookup: 50k entries grow 4→8→…→65536 = 15 reallocs).
                    if let Some(Stmt::Assign { target, .. }) = body.stmts.first() {
                        if body.stmts.len() == 1 {
                            if let Expr::Index { obj, .. } = target {
                                if let Expr::Ident {
                                    name: dict_name, ..
                                } = &**obj
                                {
                                    let ctype = names.lookup_type(dict_name.as_str()).unwrap_or("");
                                    if ctype == "zz_value" {
                                        let cid = names
                                            .lookup(dict_name.as_str())
                                            .map(str::to_string)
                                            .unwrap_or_else(|| dict_name.clone());
                                        out.push_str(&format!(
                                                "    {{ int _err = 0; zz_dict_reserve({cid}, {n}, &_err); }}\n",
                                                cid = cid,
                                                n = n
                                            ));
                                    }
                                }
                            }
                        }
                    }
                }
                out.push_str(&s);
                // Activate the read-pointer binding for the loop body so
                // `arr[i]` lowers to `*ptr` instead of an indexed read.
                if let Some((ref arr_cid, ref ptr_name, ref elem_ctype, ref idx_name)) = read_ptr {
                    self.push_flat_read_ptr(arr_cid, ptr_name, idx_name, elem_ctype);
                }
                // Per-iteration copy of the induction variable: the body sees
                // a fresh binding, so its writes cannot rewind or stall the
                // loop (matches the VM, and the boxed path below).
                if let Some(ind) = &counter {
                    if green {
                        out.push_str(&format!("    {cid} = {ind};\n"));
                    } else {
                        out.push_str(&format!("    int64_t {cid} = {ind};\n"));
                    }
                }
                // Loop-top safepoint (mirrors the VM's `Op::Safepoint`),
                // elided for concurrency-free programs (see
                // `needs_safepoint`): the call barrier blocks clang from
                // folding tight scalar loops to closed form.
                self.emit_safepoint(out, "    ");
            } else {
                // Slow path: both bounds are general expressions, use boxed loop
                // (start must be boxed exactly like the end bound: a bare
                // int64_t ident previously emitted `zz_value _s = v;` and
                // broke C compilation for variable start bounds).
                let start_key: Option<String> = match &start_expr {
                    Expr::Ident { name, .. } => Some(name.clone()),
                    Expr::Path { parts, .. } => Some(parts.join(".")),
                    _ => None,
                };
                let start_ctype: Option<&str> = start_key
                    .as_ref()
                    .and_then(|n| names.lookup_type(n))
                    .and_then(|t| match t {
                        "int64_t" => Some("int64_t"),
                        "double" => Some("double"),
                        "bool" => Some("bool"),
                        _ => None,
                    });
                // Box the end bound with its real scalar ctype so non-simple
                // end expressions (e.g. `len(a) - 1`, which lowers to a raw
                // `int64_t`) are wrapped as `zz_int(...)` instead of being
                // assigned raw to a `zz_value` slot.
                let end_ctype = self.end_expr_scalar_ctype(&end_expr, names);
                // Box the end bound: if `ev` is already a boxed zz_value
                // (e.g. `len()` on a boxed array or arithmetic on boxed
                // values, emitted as `zz_binop(...)`/`zz_call_native*`),
                // use it directly as `_e`; wrapping it in `zz_int()` would
                // be a type error (`zz_int` takes int64_t, not zz_value).
                // Otherwise `ev` is a raw scalar and gets wrapped as usual.
                let ev_boxed = if end_ctype.is_some() && ev.starts_with("zz_") {
                    ev.clone()
                } else {
                    auto_box(&ev, end_ctype)
                };
                let sv_boxed = auto_box(&sv, start_ctype);
                if green {
                    // Green: the end bound is re-read every iteration,
                    // including iterations after a resume jumped over its
                    // evaluation — a C-local `_e` would be indeterminate
                    // (silent hangs / early exits under O3). Spill it into
                    // a frame cell once at loop entry. `_s` stays a local:
                    // it is read only at driver init + guard, both of which
                    // run strictly before any suspend.
                    let (_, driver, _) = self.green_cell(names, "int64_t", true, out, None);
                    let (_, ederef, _) =
                        self.green_cell(names, "zz_value", false, out, Some("_green_arena"));
                    // Safepoint elided for concurrency-free programs (the
                    // call barrier blocks loop folding; see
                    // `needs_safepoint`). The literal keeps its exact
                    // legacy spacing when enabled.
                    let sp = if self.needs_safepoint() {
                        "                         zz_safepoint();\n"
                    } else {
                        ""
                    };
                    out.push_str(&format!(
                        "{{ zz_value _s = {sv_boxed};\n    \
                         {ederef} = {ev_boxed};\n    \
                         if (_s.tag == ZZ_INT && ({ederef}).tag == ZZ_INT) {{\n        \
                         for ({driver} = _s.i; {driver} < ({ederef}).i; {driver}++) {{\n            \
                         {cid} = {driver};\n            \
                         {sp}"
                    ));
                } else {
                    // Same safepoint gate as the green path above.
                    let sp = if self.needs_safepoint() {
                        "                     zz_safepoint();\n"
                    } else {
                        ""
                    };
                    let s = format!(
                        "{{ zz_value _s = {sv_boxed}; zz_value _e = {ev_boxed};\n    \
                     if (_s.tag == ZZ_INT && _e.tag == ZZ_INT) {{\n        \
                     for (int64_t {cid}_i = _s.i; {cid}_i < _e.i; {cid}_i++) {{\n            \
                     int64_t {cid} = {cid}_i;\n            \
                     {sp}"
                    );
                    out.push_str(&s);
                    // Record array length for bounds-check elimination:
                    // `for i in 0..len(arr)` means `arr[i]` is provably in
                    // bounds because `i < len(arr)` (the loop condition).
                    if let Expr::Call { callee, args, .. } = &end_expr {
                        if let Expr::Ident {
                            name: callee_name, ..
                        } = callee.as_ref()
                        {
                            if callee_name == "len" && args.len() == 1 {
                                if let Expr::Ident { name: arr_name, .. } = &args[0] {
                                    names
                                        .array_len_exprs
                                        .insert(arr_name.clone(), format!("({ev_boxed}).i"));
                                    names.set_loop_bound(v.clone(), format!("({ev_boxed}).i"));
                                }
                            }
                        }
                    }
                }
            }
            // Loop body is never a function tail.
            // A captured loop variable gets a per-iteration shared cell so
            // closures created inside the loop each see their own iteration.
            // Body writes go to the cell; the raw loop variable keeps driving
            // iteration. Green closures mirror this with frame cells: the
            // driver stays put while a fresh per-iteration copy cell shadows
            // it for the body (spawned closures dup at creation, so later
            // iterations cannot disturb them — same isolation as below).
            let loop_cell: Option<String> = if names.capture_set.contains(v) || loop_var_written {
                if green {
                    let (ptr2, deref2, n2) = self.green_cell(names, "int64_t", true, out, None);
                    out.push_str(&format!("    {deref2} = {cid};\n"));
                    names.enter_cell(v, &ptr2, &deref2, "int64_t", n2);
                    Some(v.clone())
                } else {
                    let n = names.bump_counter();
                    let ptr = format!("_cell{n}");
                    let deref = NameCtx::owner_deref(&ptr);
                    out.push_str(&format!(
                        "    int64_t *{ptr} = (int64_t*)malloc(sizeof(int64_t));\n"
                    ));
                    out.push_str(&format!("    {deref} = {cid};\n"));
                    names.enter_cell(v, &ptr, &deref, "int64_t", n);
                    Some(v.clone())
                }
            } else {
                None
            };
            if let Some((name, _)) = &loop_arena {
                self.loop_arenas.borrow_mut().push(name.clone());
                *self.current_loop_arena.borrow_mut() = Some(name.clone());
            }
            // Per-iteration scope: body-declared heap locals release at the
            // bottom (loop_scope_end) instead of accumulating per iteration.
            let body_scope = self.loop_scope_begin(names);
            if let Some(bound) = for_loop_bound {
                names.set_loop_bound(v.clone(), bound);
            }
            // Reset the per-loop accumulator name set so that a redeclared
            // accumulator (e.g. `row := ""` at the top of each iteration) can
            // be hoisted again on every iteration. Without this, the name
            // stays in `accumulated_names` from the first iteration and the
            // string-builder fast path is skipped on later iterations.
            self.accumulated_names.borrow_mut().clear();
            // Loop firewall for literal-length/index-forwarding knowledge
            // (see the `while` guard fix, #350): the body reruns every
            // iteration and may reassign, so pre-loop folds would go stale
            // on later iterations; end-of-body knowledge is likewise
            // unsound past the exit (zero-trip loops skip the body).
            names.clear_array_lens();
            // Pointer store optimization: emit *ptr++ = val instead of
            // arr[k] = val for SIMD-friendly stores.
            if let Some((ref _arr_cid, ref elem_ctype)) = ptr_store {
                if let Stmt::Assign {
                    target: _, value, ..
                } = &body.stmts[0]
                {
                    // Emit raw value for flat array store (no boxing).
                    let val_raw = match value {
                        Expr::Bool { value, .. } => {
                            if *value {
                                "true".to_string()
                            } else {
                                "false".to_string()
                            }
                        }
                        Expr::Int { value, .. } => value.to_string(),
                        Expr::Float { value, .. } => value.to_string(),
                        _ => {
                            // Fall back to boxed emission for complex values
                            let emitted = self.emit_expr(value, names, out);
                            match elem_ctype.as_str() {
                                "bool" => format!("({emitted}).b"),
                                "int64_t" => format!("({emitted}).i"),
                                "double" => format!("({emitted}).f"),
                                _ => emitted,
                            }
                        }
                    };
                    out.push_str(&format!("    *ptr++ = {val_raw};\n"));
                }
            } else {
                for bstmt in &body.stmts {
                    self.emit_stmt(bstmt, names, out, false);
                }
            }
            // Deactivate the read-pointer binding now that the loop body
            // has been fully lowered.
            if read_ptr.is_some() {
                self.pop_flat_read_ptr();
            }
            self.loop_scope_end(names, out, body_scope);
            names.clear_array_lens();
            // Keep the arena scaffolding only when the body actually
            // allocated into it (see the note at `arena_decl_at`).
            let arena_used = match &loop_arena {
                Some((name, _)) => out[arena_decl_at..].contains(name.as_str()),
                None => false,
            };
            if let Some((name, arena_size)) = &loop_arena {
                self.loop_arenas.borrow_mut().pop();
                *self.current_loop_arena.borrow_mut() = self.loop_arenas.borrow().last().cloned();
                if arena_used {
                    out.insert_str(
                        arena_decl_at,
                        &format!(
                            "    zz_arena {name};\n    zz_arena_init(&{name}, {arena_size});\n"
                        ),
                    );
                    // Per-iteration reset: every arena allocation made inside
                    // this iteration is reclaimed in O(1), so the sub-arena's
                    // buffer is reused indefinitely without growing the heap
                    // footprint.
                    out.push_str(&format!("    zz_arena_reset(&{name});\n"));
                }
            }
            out.push_str("    }\n");
            if !end_is_scalar {
                out.push_str("    }\n}\n");
            }
            // Clear the pre-reserve flag so later push calls outside this
            // loop regain the grow guard.
            self.skip_flat_push_grow.set(false);
            // Free the sub-arena's buffer once the loop completes.
            if let Some((name, _)) = &loop_arena {
                if arena_used {
                    out.push_str(&format!("    zz_arena_destroy(&{name});\n"));
                }
            }
            if let Some(cell_name) = loop_cell {
                // Pop the per-iteration cell shadow, then the raw loop var.
                names.leave(&cell_name);
                names.pop_cell(&cell_name);
            }
            if green {
                // Green driver is itself a frame cell: retire its records.
                names.pop_cell(v);
            }
            names.leave(v);
        } else {
            // For-in over an array or dict: evaluate the iterable, then
            // dispatch based on the runtime tag.
            // Check for flat arrays (scalar or struct) — these lower to
            // direct C pointer indexing instead of zz_value boxed iteration.
            // The flat fast path binds exactly one loop variable (the two-var
            // shape is only meaningful for dicts / pair arrays, which are
            // boxed). Anything else falls through to the boxed path.
            let flat_iter = if vars.len() == 1 {
                // Resolve the iterable name: `arr` (Ident) or `ns.arr` (Path
                // for namespaced globals).
                let (iter_name_str, ctype) = match iter {
                    Expr::Ident {
                        name: iter_name, ..
                    } => (iter_name.to_string(), names.lookup_type(iter_name)),
                    Expr::Path { parts, .. } if parts.len() == 2 => {
                        let joined = parts.join(".");
                        let ctype = names.lookup_type(&joined);
                        (joined, ctype)
                    }
                    _ => (String::new(), None),
                };
                if !iter_name_str.is_empty() {
                    if let Some(ctype) = ctype {
                        if let Some(elem_ctype) = self.scalar_array_from_ptr(ctype) {
                            let arr_cid = names.lookup_or_name(&iter_name_str);
                            let len_key = format!("{}_len", iter_name_str);
                            let len_cid = names.lookup_or_name(&len_key);
                            Some(("scalar", elem_ctype.to_string(), arr_cid, len_cid))
                        } else if let Some(sname) = self.flat_array_from_ptr(ctype) {
                            let arr_cid = names.lookup_or_name(&iter_name_str);
                            let len_cid = names.lookup_or_name(&format!("{}_len", iter_name_str));
                            Some(("struct", sname, arr_cid, len_cid))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((kind, elem_ctype, arr_cid, len_cid)) = flat_iter {
                // Flat array iteration: direct pointer indexing, no boxing
                // of the array itself. Scalar elements are boxed to zz_value
                // for the loop body; struct elements stay raw C structs
                // (boxed only when a closure captures the loop variable).
                let item_scope = self.loop_scope_begin(names);
                let v = &vars[0].name;
                let cid = names.enter(v);
                let raw_elem = kind == "struct";
                // Flat elements are raw C values: bind scalar loop vars as
                // raw scalars too, so `total = total + x` lowers to a plain
                // C add instead of box → zz_binop → unbox per iteration.
                // Any boxed use site auto-boxes the raw value through the
                // normal `auto_box` paths.
                let elem_ctype_for_body = if raw_elem {
                    // `elem_ctype` is the demangled/dotted ZZ name (e.g.
                    // `flat_arrays.Pt`) from `flat_array_from_ptr`; mangle it
                    // to the real C typedef (`zz_struct_flat__arrays_Pt`) for
                    // emission. Keep `elem_ctype` dotted: `box_raw_struct`
                    // looks it up in `tp.structs` by un-mangled key below.
                    format!("zz_struct_{}", mangle(&elem_ctype))
                } else {
                    elem_ctype.to_string()
                };
                if let Some(vec) = names.stack.get_mut(v) {
                    if let Some((_, existing_ty)) = vec.last_mut() {
                        *existing_ty = elem_ctype_for_body.clone();
                    }
                }
                let idx = names.fresh("_idx");
                let len_var = names.fresh("_len");
                out.push_str(&format!("    int64_t {idx} = 0;\n"));
                out.push_str(&format!("    int64_t {len_var} = {len_cid};\n"));
                out.push_str(&format!("    for (; {idx} < {len_var}; {idx}++) {{\n"));
                self.emit_safepoint(out, "    ");
                let raw_access = format!("({arr_cid})[{idx}]");
                // Both flat element kinds are raw C values (scalar or
                // unboxed struct); never box them for the body binding.
                let elem_access = raw_access;
                if names.capture_set.contains(v) {
                    let n = names.bump_counter();
                    let ptr = format!("_cell{n}");
                    let deref = NameCtx::owner_deref(&ptr);
                    // Captured loop vars live in heap cells shared with the
                    // closure; a raw element must be boxed first.
                    let boxed = if raw_elem {
                        self.box_raw_struct(&elem_ctype, &elem_access, names, out)
                    } else {
                        auto_box(&elem_access, Some(&elem_ctype))
                    };
                    out.push_str(&format!(
                        "        zz_value *{ptr} = (zz_value*)malloc(sizeof(zz_value));\n"
                    ));
                    out.push_str(&format!("        {deref} = {boxed};\n"));
                    names.enter_cell(v, &ptr, &deref, "zz_value", n);
                } else if raw_elem {
                    // SROA: register the loop var so `p.x` rewrites to
                    // `({arr})[_idx].x` directly, eliminating the per-iteration
                    // struct copy. Still declare the struct (clang -O3 SROA's
                    // it away if unused); the declaration is needed as a
                    // fallback if field_read_scalar's SROA path doesn't fire.
                    names.flat_struct_loop_vars.insert(
                        v.clone(),
                        (arr_cid.clone(), idx.clone(), elem_ctype_for_body.clone()),
                    );
                    out.push_str(&format!(
                        "        {elem_ctype_for_body} {cid} = {elem_access};\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "        {elem_ctype_for_body} {cid} = {elem_access};\n"
                    ));
                }
                names.clear_array_lens();
                for bstmt in &body.stmts {
                    self.emit_stmt(bstmt, names, out, false);
                }
                self.loop_scope_end(names, out, item_scope);
                names.clear_array_lens();
                out.push_str("    }\n");
                // Clear SROA loop-var registration so it doesn't leak into
                // code after the loop.
                names.flat_struct_loop_vars.remove(v);
                // The flat path is self-contained; the boxed path below
                // declares the iterable temp and the per-iteration locals.
                return;
            }
            let iter_val = self.emit_expr(iter, names, out);
            let green_iter = self.green_active();
            // Green: the iterable temp must survive a suspend (a resume
            // may land inside the loop).
            let iter_tmp: String = if green_iter {
                let (_, deref, _) =
                    self.green_cell(names, "zz_value", false, out, Some("_green_arena"));
                out.push_str(&format!("    {deref} = {iter_val};\n"));
                deref
            } else {
                let iter_tmp = names.fresh("_iter");
                out.push_str(&format!("    zz_value {iter_tmp} = {iter_val};\n"));
                iter_tmp
            };

            if vars.len() == 1 {
                // for x in <array|dict>: iterate array elements or dict keys.
                // Enter a scope so redeclarations inside the body (e.g.
                // `total := total + item`) don't leak past the loop boundary.
                // The marker also drives per-iteration releases at the
                // bottom (loop_scope_end): the item clone frees with it.
                let item_scope = self.loop_scope_begin(names);
                let v = &vars[0].name;
                // Green: per-iteration item is a frame cell (fresh when a
                // nested closure may capture it — same isolation as the
                // blocking path's per-iteration cells — else reused).
                let cid: String = if green_iter {
                    let captured = names.capture_set.contains(v);
                    let (ptr, deref, n) = self.green_cell(
                        names,
                        "zz_value",
                        captured,
                        out,
                        if captured { None } else { Some("_green_arena") },
                    );
                    names.enter_cell(v, &ptr, &deref, "zz_value", n);
                    deref
                } else {
                    let cid = names.enter(v);
                    // Update type to zz_value (array elements / dict keys are boxed)
                    if let Some(vec) = names.stack.get_mut(v) {
                        if let Some((_, existing_ty)) = vec.last_mut() {
                            *existing_ty = "zz_value".to_string();
                        }
                    }
                    cid
                };
                // Green: loop drivers live in frame cells (a resume may
                // land inside the loop); plain path keeps stack counters.
                let (idx, len): (String, String) = if green_iter {
                    let (_, ideref, _) =
                        self.green_cell(names, "int64_t", false, out, Some("_green_arena"));
                    let (_, lderef, _) =
                        self.green_cell(names, "int64_t", false, out, Some("_green_arena"));
                    out.push_str(&format!("    {ideref} = 0;\n"));
                    out.push_str(&format!(
                        "    {lderef} = ({iter_tmp}.tag == ZZ_ARRAY) ? (int64_t){iter_tmp}.arr->len\n\
                         : ({iter_tmp}.tag == ZZ_BYTES) ? (int64_t)({iter_tmp}.bytes ? {iter_tmp}.bytes->len : 0)\n\
                         : ({iter_tmp}.tag == ZZ_FLAT_STR_ARRAY) ? (int64_t){iter_tmp}.flat_str->len\n\
                         : ({iter_tmp}.tag == ZZ_DICT) ? (int64_t){iter_tmp}.dict->len : 0;\n"
                    ));
                    (ideref, lderef)
                } else {
                    let idx = names.fresh("_idx");
                    let len = names.fresh("_len");
                    out.push_str(&format!("    int64_t {idx} = 0;\n"));
                    out.push_str(&format!(
                        "    int64_t {len} = ({iter_tmp}.tag == ZZ_ARRAY) ? (int64_t){iter_tmp}.arr->len\n\
                         : ({iter_tmp}.tag == ZZ_BYTES) ? (int64_t)({iter_tmp}.bytes ? {iter_tmp}.bytes->len : 0)\n\
                         : ({iter_tmp}.tag == ZZ_FLAT_STR_ARRAY) ? (int64_t){iter_tmp}.flat_str->len\n\
                         : ({iter_tmp}.tag == ZZ_DICT) ? (int64_t){iter_tmp}.dict->len : 0;\n"
                    ));
                    (idx, len)
                };
                out.push_str(&format!("    for (; {idx} < {len}; {idx}++) {{\n"));
                self.emit_safepoint(out, "    ");
                // Green: the item is a frame cell (assigned, never
                // declared); plain path declares the per-iteration local.
                if green_iter {
                    out.push_str(&format!(
                        "        {cid} = ({iter_tmp}.tag == ZZ_ARRAY)\n\
                         ? zz_clone({iter_tmp}.arr->items[{idx}])\n\
                         : ({iter_tmp}.tag == ZZ_FLAT_STR_ARRAY)\n\
                         ? zz_str_new({iter_tmp}.flat_str->pairs[{idx}].ptr, {iter_tmp}.flat_str->pairs[{idx}].len)\n\
                         : (({iter_tmp}.tag == ZZ_BYTES)\n\
                         ? (zz_value){{ZZ_INT, {{.i = (int64_t){iter_tmp}.bytes->buf->data[{iter_tmp}.bytes->off + (size_t){idx}]}}}}\n\
                         : zz_clone({iter_tmp}.dict->entries[{idx}].key));\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "        zz_value {cid} = ({iter_tmp}.tag == ZZ_ARRAY)\n\
                         ? zz_clone({iter_tmp}.arr->items[{idx}])\n\
                         : ({iter_tmp}.tag == ZZ_FLAT_STR_ARRAY)\n\
                         ? zz_str_new({iter_tmp}.flat_str->pairs[{idx}].ptr, {iter_tmp}.flat_str->pairs[{idx}].len)\n\
                         : (({iter_tmp}.tag == ZZ_BYTES)\n\
                         ? (zz_value){{ZZ_INT, {{.i = (int64_t){iter_tmp}.bytes->buf->data[{iter_tmp}.bytes->off + (size_t){idx}]}}}}\n\
                         : zz_clone({iter_tmp}.dict->entries[{idx}].key));\n"
                    ));
                }
                // Captured iteration variable: per-iteration shared cell.
                // Green skips this: the item is already a frame cell
                // (fresh per iteration when captured).
                if !green_iter && names.capture_set.contains(v) {
                    let n = names.bump_counter();
                    let ptr = format!("_cell{n}");
                    let deref = NameCtx::owner_deref(&ptr);
                    out.push_str(&format!(
                        "        zz_value *{ptr} = (zz_value*)malloc(sizeof(zz_value));\n"
                    ));
                    out.push_str(&format!("        {deref} = {cid};\n"));
                    names.enter_cell(v, &ptr, &deref, "zz_value", n);
                }
                // Same loop firewall as above (#350).
                names.clear_array_lens();
                for bstmt in &body.stmts {
                    self.emit_stmt(bstmt, names, out, false);
                }
                self.loop_scope_end(names, out, item_scope);
                names.clear_array_lens();
                out.push_str("    }\n");
            } else if vars.len() == 2 {
                // for k, v in <dict> — dict entries — or
                // for i, x in <array of pairs> (e.g. `xs.enumerate()`) —
                // tuple elements. Runtime tag dispatch like the 1-var path.
                // Marker covers both item clones for per-iteration release.
                let pair_scope = self.loop_scope_begin(names);
                let k_name = &vars[0].name;
                let v_name = &vars[1].name;
                // Green: per-iteration items are frame cells (fresh when
                // capturable, reused otherwise); drivers likewise.
                let (k_cid, v_cid): (String, String) = if green_iter {
                    let k_cap = names.capture_set.contains(k_name);
                    let (kptr, kderef, kn) = self.green_cell(
                        names,
                        "zz_value",
                        k_cap,
                        out,
                        if k_cap { None } else { Some("_green_arena") },
                    );
                    names.enter_cell(k_name, &kptr, &kderef, "zz_value", kn);
                    let v_cap = names.capture_set.contains(v_name);
                    let (vptr, vderef, vn) = self.green_cell(
                        names,
                        "zz_value",
                        v_cap,
                        out,
                        if v_cap { None } else { Some("_green_arena") },
                    );
                    names.enter_cell(v_name, &vptr, &vderef, "zz_value", vn);
                    (kderef, vderef)
                } else {
                    let k_cid = names.enter(k_name);
                    let v_cid = names.enter(v_name);
                    if let Some(vec) = names.stack.get_mut(k_name) {
                        if let Some((_, ty)) = vec.last_mut() {
                            *ty = "zz_value".to_string();
                        }
                    }
                    if let Some(vec) = names.stack.get_mut(v_name) {
                        if let Some((_, ty)) = vec.last_mut() {
                            *ty = "zz_value".to_string();
                        }
                    }
                    (k_cid, v_cid)
                };
                // Green: drivers are frame cells (a resume may land inside
                // the loop); plain path keeps stack counters. Length covers
                // both arrays (pairs) and dicts.
                //
                // Pairs come in two shapes: `enumerate()`/`zip()` build real
                // `ZZ_TUPLE` values (payload → heap array), while tuple
                // literals lower as plain arrays — handle both.
                let pair_access = |pair: &str, idx: u8, pe: &str| {
                    format!(
                        "(({pair}.tag == ZZ_TUPLE) \
                         ? zz_clone(((zz_value*)({pair}.payload))->arr->items[{idx}]) \
                         : zz_index_get({pair}, zz_int({idx}), &{pe}))"
                    )
                };
                if green_iter {
                    let (_, ideref, _) =
                        self.green_cell(names, "int64_t", false, out, Some("_green_arena"));
                    let (_, lderef, _) =
                        self.green_cell(names, "int64_t", false, out, Some("_green_arena"));
                    out.push_str(&format!("    {ideref} = 0;\n"));
                    out.push_str(&format!(
                        "    {lderef} = ({iter_tmp}.tag == ZZ_ARRAY) ? (int64_t){iter_tmp}.arr->len : ({iter_tmp}.tag == ZZ_DICT) ? (int64_t){iter_tmp}.dict->len : 0;\n"
                    ));
                    out.push_str(&format!("    for (; {ideref} < {lderef}; {ideref}++) {{\n"));
                    self.emit_safepoint(out, "    ");
                    let (_, pederef, _) =
                        self.green_cell(names, "int", false, out, Some("_green_arena"));
                    out.push_str(&format!("    {pederef} = 0;\n"));
                    let (_, pairderef, _) =
                        self.green_cell(names, "zz_value", false, out, Some("_green_arena"));
                    out.push_str(&format!(
                        "    {pairderef} = ({iter_tmp}.tag == ZZ_ARRAY) ? zz_clone({iter_tmp}.arr->items[{ideref}]) : zz_unit();\n"
                    ));
                    let k_pair = pair_access(&pairderef, 0, &pederef);
                    let v_pair = pair_access(&pairderef, 1, &pederef);
                    out.push_str(&format!(
                        "        {k_cid} = ({iter_tmp}.tag == ZZ_ARRAY)\n\
                         ? {k_pair}\n\
                         : zz_clone({iter_tmp}.dict->entries[{ideref}].key);\n"
                    ));
                    out.push_str(&format!(
                        "        {v_cid} = ({iter_tmp}.tag == ZZ_ARRAY)\n\
                         ? {v_pair}\n\
                         : zz_clone({iter_tmp}.dict->entries[{ideref}].val);\n"
                    ));
                } else {
                    let idx = names.fresh("_idx");
                    let len = names.fresh("_len");
                    out.push_str(&format!("    int64_t {idx} = 0;\n"));
                    out.push_str(&format!(
                        "    int64_t {len} = ({iter_tmp}.tag == ZZ_ARRAY) ? (int64_t){iter_tmp}.arr->len : ({iter_tmp}.tag == ZZ_DICT) ? (int64_t){iter_tmp}.dict->len : 0;\n"
                    ));
                    out.push_str(&format!("    for (; {idx} < {len}; {idx}++) {{\n"));
                    self.emit_safepoint(out, "    ");
                    let pe = names.fresh("_pe");
                    out.push_str(&format!("    int {pe} = 0;\n"));
                    let pair = names.fresh("_pair");
                    out.push_str(&format!(
                        "    zz_value {pair} = ({iter_tmp}.tag == ZZ_ARRAY) ? zz_clone({iter_tmp}.arr->items[{idx}]) : zz_unit();\n"
                    ));
                    let k_pair = pair_access(&pair, 0, &pe);
                    let v_pair = pair_access(&pair, 1, &pe);
                    out.push_str(&format!(
                        "        zz_value {k_cid} = ({iter_tmp}.tag == ZZ_ARRAY)\n\
                         ? {k_pair}\n\
                         : zz_clone({iter_tmp}.dict->entries[{idx}].key);\n"
                    ));
                    out.push_str(&format!(
                        "        zz_value {v_cid} = ({iter_tmp}.tag == ZZ_ARRAY)\n\
                         ? {v_pair}\n\
                         : zz_clone({iter_tmp}.dict->entries[{idx}].val);\n"
                    ));
                }
                // Captured iteration variables: per-iteration shared cells.
                // Green skips this: items are already frame cells (fresh
                // per iteration when captured).
                if !green_iter {
                    for (lname, raw) in [
                        (k_name.as_str(), k_cid.as_str()),
                        (v_name.as_str(), v_cid.as_str()),
                    ] {
                        if names.capture_set.contains(lname) {
                            let n = names.bump_counter();
                            let ptr = format!("_cell{n}");
                            let deref = NameCtx::owner_deref(&ptr);
                            out.push_str(&format!(
                                "        zz_value *{ptr} = (zz_value*)malloc(sizeof(zz_value));\n"
                            ));
                            out.push_str(&format!("        {deref} = {raw};\n"));
                            names.enter_cell(lname, &ptr, &deref, "zz_value", n);
                        }
                    }
                }
                // Same loop firewall as above (#350).
                names.clear_array_lens();
                for bstmt in &body.stmts {
                    self.emit_stmt(bstmt, names, out, false);
                }
                self.loop_scope_end(names, out, pair_scope);
                names.clear_array_lens();
                out.push_str("    }\n");
            }
        }
        self.zero_init_loop_vars.borrow_mut().clear();
    }

    /// Emit a function body block. `tail_value` says whether the final
    /// statement's value is the body's value: `true` for closures (and
    /// value-position blocks), `false` for named functions, whose body
    /// falls off with `unit` and yields values only through `return`.
    /// With `tail_value = true` this preserves `__tail` entries so
    /// `last_stmt_value` can use them; with `false` the tail is compiled
    /// in discard position and nothing is left for a value return.
    pub(crate) fn emit_func_block(
        &self,
        block: &Block,
        names: &mut NameCtx,
        out: &mut String,
        tail_value: bool,
    ) {
        names.clear_array_lens();
        // Flat-array eligibility is a property of the whole body (a use
        // outside the declaring block still disqualifies the binding), so
        // compute it before emitting any statement of this body. Nested
        // block/closure bodies recompute their own set; restore ours after.
        let outer_flat = std::mem::take(&mut names.flat_locals);
        // Element types are per-body too: a stale entry from another function
        // that happens to declare the same name must not pick the flat layout
        // with the wrong element type.
        let outer_flat_scalar = std::mem::take(&mut names.flat_scalar_types);
        let outer_flat_rows = std::mem::take(&mut names.flat_rows);
        let outer_flat_row_inner = std::mem::take(&mut names.flat_row_inner);
        // Flow facts are per body too: a non-negative loop counter from
        // another function must never reach an index check here.
        let outer_nonneg = std::mem::take(&mut names.nonneg);
        let outer_fresh_dict = std::mem::take(&mut names.fresh_dict_locals);
        names.flat_locals = self.body_flat_locals(block, names);
        names.fresh_dict_locals = crate::param_escape::fresh_dict_locals(block);
        // Dead-variable release: after a variable's last top-level use,
        // emit `zz_release` to free refcounted containers (arrays, dicts,
        // strings) early instead of holding them to end of scope. This cuts
        // peak RSS on programs that build large intermediate containers
        // (e.g. closure_chain: `nums` released after `map`, `doubled`
        // released after `filter`). Only releases variables whose last use
        // is top-level and that are not used again inside a later nested
        // block (loops/if arms), so it is conservative and correct.
        let (last_top_level, max_nested) = self.compute_last_uses(block);
        let n = block.stmts.len();
        for (i, stmt) in block.stmts.iter().enumerate() {
            let is_tail = tail_value && i == n - 1;
            self.emit_stmt(stmt, names, out, is_tail);
            self.emit_dead_releases(i, &last_top_level, &max_nested, names, out);
        }
        names.flat_locals = outer_flat;
        names.flat_scalar_types = outer_flat_scalar;
        names.flat_rows = outer_flat_rows;
        names.flat_row_inner = outer_flat_row_inner;
        names.nonneg = outer_nonneg;
        names.fresh_dict_locals = outer_fresh_dict;
    }

    // ── Dead-variable release analysis ──────────────────────────────

    /// Compute, for every variable, (a) the index of the last top-level
    /// statement that reads it, and (b) the maximum statement index at
    /// which it is read inside a nested block (loop body, if arm, match
    /// arm, closure body). A variable is releasable after statement `i`
    /// when its last top-level use is `i` and it has no nested-block use
    /// at an index greater than `i`.
    fn compute_last_uses(&self, block: &Block) -> (HashMap<String, usize>, HashMap<String, usize>) {
        let mut last_top_level: HashMap<String, usize> = HashMap::new();
        let mut max_nested: HashMap<String, usize> = HashMap::new();
        for (i, stmt) in block.stmts.iter().enumerate() {
            self.collect_stmt_uses(stmt, i, &mut last_top_level, &mut max_nested);
        }
        (last_top_level, max_nested)
    }

    /// Walk one top-level statement, recording `Expr::Ident` reads. The
    /// statement's own expressions are top-level (`in_nested=false`);
    /// nested blocks (loop bodies, if arms, closure bodies) are walked
    /// with `in_nested=true`.
    fn collect_stmt_uses(
        &self,
        stmt: &Stmt,
        index: usize,
        last_top_level: &mut HashMap<String, usize>,
        max_nested: &mut HashMap<String, usize>,
    ) {
        match stmt {
            Stmt::Decl { value, .. } => {
                self.collect_expr_uses(value, index, false, last_top_level, max_nested);
            }
            Stmt::Assign { target, value, .. } => {
                self.collect_expr_uses(target, index, false, last_top_level, max_nested);
                self.collect_expr_uses(value, index, false, last_top_level, max_nested);
            }
            Stmt::CompoundAssign { target, value, .. } => {
                self.collect_expr_uses(target, index, false, last_top_level, max_nested);
                self.collect_expr_uses(value, index, false, last_top_level, max_nested);
            }
            Stmt::For { iter, body, .. } => {
                self.collect_expr_uses(iter, index, false, last_top_level, max_nested);
                self.collect_block_uses(body, index, last_top_level, max_nested);
            }
            Stmt::Expr(expr) => {
                self.collect_expr_uses(expr, index, false, last_top_level, max_nested);
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.collect_expr_uses(v, index, false, last_top_level, max_nested);
                }
            }
            Stmt::Defer { expr, .. } => {
                self.collect_expr_uses(expr, index, false, last_top_level, max_nested);
            }
            Stmt::Atomic { body, .. } => {
                self.collect_block_uses(body, index, last_top_level, max_nested);
            }
            Stmt::Func { body, .. } => {
                self.collect_block_uses(body, index, last_top_level, max_nested);
            }
            Stmt::Impl { methods, .. } => {
                for m in methods {
                    self.collect_stmt_uses(m, index, last_top_level, max_nested);
                }
            }
            Stmt::Destructure { value, .. } => {
                self.collect_expr_uses(value, index, false, last_top_level, max_nested);
            }
            Stmt::Import { .. }
            | Stmt::Struct { .. }
            | Stmt::TypeAlias { .. }
            | Stmt::Enum { .. }
            | Stmt::Trait { .. }
            | Stmt::Break { .. }
            | Stmt::Continue { .. }
            | Stmt::ExternBlock { .. }
            | Stmt::Link { .. } => {}
        }
    }

    /// Walk a block (always a nested context) and record all ident reads.
    fn collect_block_uses(
        &self,
        block: &Block,
        index: usize,
        last_top_level: &mut HashMap<String, usize>,
        max_nested: &mut HashMap<String, usize>,
    ) {
        for stmt in &block.stmts {
            self.collect_stmt_uses(stmt, index, last_top_level, max_nested);
        }
    }

    /// Walk one expression, recording `Expr::Ident` reads. `in_nested`
    /// selects whether reads go into `max_nested` (true) or
    /// `last_top_level` (false). Closure bodies are treated as nested
    /// (captured variables stay alive via the closure).
    fn collect_expr_uses(
        &self,
        expr: &Expr,
        index: usize,
        in_nested: bool,
        last_top_level: &mut HashMap<String, usize>,
        max_nested: &mut HashMap<String, usize>,
    ) {
        match expr {
            Expr::Ident { name, .. } => {
                if in_nested {
                    max_nested
                        .entry(name.clone())
                        .and_modify(|v| *v = (*v).max(index))
                        .or_insert(index);
                } else {
                    last_top_level
                        .entry(name.clone())
                        .and_modify(|v| *v = (*v).max(index))
                        .or_insert(index);
                }
            }
            // A dotted path (`a.len()`, `std.str.length`) reads its first
            // segment when that segment names a local variable (e.g. a method
            // call on a local). Record it as a use so the dead-variable
            // release analysis doesn't free the variable too early.
            // Non-variable segments (module namespaces, type names) are
            // filtered out by `emit_dead_releases` via `names.lookup`.
            Expr::Path { parts, .. } => {
                for part in parts {
                    if in_nested {
                        max_nested
                            .entry(part.clone())
                            .and_modify(|v| *v = (*v).max(index))
                            .or_insert(index);
                    } else {
                        last_top_level
                            .entry(part.clone())
                            .and_modify(|v| *v = (*v).max(index))
                            .or_insert(index);
                    }
                }
            }
            Expr::Block(block) => {
                self.collect_block_uses(block, index, last_top_level, max_nested);
            }
            Expr::Call {
                callee,
                args,
                named,
                ..
            } => {
                self.collect_expr_uses(callee, index, in_nested, last_top_level, max_nested);
                for a in args {
                    self.collect_expr_uses(a, index, in_nested, last_top_level, max_nested);
                }
                for (_, v) in named {
                    self.collect_expr_uses(v, index, in_nested, last_top_level, max_nested);
                }
            }
            Expr::Closure { body, .. } => {
                self.collect_expr_uses(body, index, true, last_top_level, max_nested);
            }
            Expr::If {
                cond, then, els, ..
            } => {
                self.collect_expr_uses(cond, index, false, last_top_level, max_nested);
                self.collect_block_uses(then, index, last_top_level, max_nested);
                if let Some(e) = els {
                    self.collect_expr_uses(e, index, false, last_top_level, max_nested);
                }
            }
            Expr::While { cond, body, .. } => {
                self.collect_expr_uses(cond, index, false, last_top_level, max_nested);
                self.collect_block_uses(body, index, last_top_level, max_nested);
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                self.collect_expr_uses(scrutinee, index, false, last_top_level, max_nested);
                for arm in arms {
                    self.collect_expr_uses(&arm.body, index, true, last_top_level, max_nested);
                    if let Some(g) = &arm.guard {
                        self.collect_expr_uses(g, index, true, last_top_level, max_nested);
                    }
                }
            }
            Expr::Binary { left, right, .. } => {
                self.collect_expr_uses(left, index, in_nested, last_top_level, max_nested);
                self.collect_expr_uses(right, index, in_nested, last_top_level, max_nested);
            }
            Expr::Unary { expr, .. } => {
                self.collect_expr_uses(expr, index, in_nested, last_top_level, max_nested);
            }
            Expr::Index {
                obj, index: idx, ..
            } => {
                self.collect_expr_uses(obj, index, in_nested, last_top_level, max_nested);
                self.collect_expr_uses(idx, index, in_nested, last_top_level, max_nested);
            }
            Expr::Field { obj, .. } => {
                self.collect_expr_uses(obj, index, in_nested, last_top_level, max_nested);
            }
            Expr::Array { elems, .. } => {
                for e in elems {
                    self.collect_expr_uses(e, index, in_nested, last_top_level, max_nested);
                }
            }
            Expr::Dict { entries, .. } => {
                for (k, v) in entries {
                    self.collect_expr_uses(k, index, in_nested, last_top_level, max_nested);
                    self.collect_expr_uses(v, index, in_nested, last_top_level, max_nested);
                }
            }
            Expr::Paren { expr, .. } => {
                self.collect_expr_uses(expr, index, in_nested, last_top_level, max_nested);
            }
            Expr::Int { .. }
            | Expr::Float { .. }
            | Expr::Bool { .. }
            | Expr::Str { .. }
            | Expr::Fmt { .. }
            | Expr::Try { .. } => {}
            _ => {}
        }
    }

    /// After emitting statement `i`, release any variable whose last
    /// top-level use was `i` and that is not used inside a later nested
    /// block. Only refcounted bindings (arrays, dicts, strings, objects)
    /// are released; scalars and captured variables (cell derefs) are not.
    fn emit_dead_releases(
        &self,
        index: usize,
        last_top_level: &HashMap<String, usize>,
        max_nested: &HashMap<String, usize>,
        names: &mut NameCtx,
        out: &mut String,
    ) {
        for (name, &last_i) in last_top_level.iter() {
            if last_i != index {
                continue;
            }
            // Not used in a nested block after this statement → safe to release.
            if max_nested.get(name).is_some_and(|&m| m > index) {
                continue;
            }
            let Some(cid) = names.lookup(name) else {
                continue;
            };
            // Skip captured variables (cell derefs like `(*_cellN)`) — they
            // are owned by closures, not by this scope.
            if cid.starts_with('(') || cid.starts_with('*') {
                continue;
            }
            let Some(ty) = names.lookup_type(name) else {
                continue;
            };
            // Only boxed refcounted values (C type `zz_value`) need
            // releasing. Scalars (int64_t/double/bool) and raw structs
            // (zz_struct_*) are Copy and must not be released.
            if ty != "zz_value" {
                continue;
            }
            // Function-scope zz_value locals already carry a
            // `cleanup(zz_release)` attribute that releases them at end of
            // scope. Releasing here too would double-free. Loop-body locals
            // (depth > 0) have no cleanup attribute and rely on dead-release
            // plus `loop_scope_end`, so they are still released here.
            if self.loop_scope_depth.get() == 0 {
                continue;
            }
            out.push_str(&format!("    zz_release(&{});\n", cid));
        }
    }

    /// The last statement of a function body — if it's an expression, that
    /// becomes the implicit return value. Handles tail calls, plain
    /// expression tails, and tail if/else (returning from each branch).
    pub(crate) fn last_stmt_value(
        &self,
        block: &Block,
        names: &mut NameCtx,
        out: &mut String,
    ) -> Option<()> {
        if let Some(Stmt::Expr(e)) = block.stmts.last() {
            if matches!(e, Expr::If { .. }) {
                self.emit_tail_expr(e, names, out);
                return Some(());
            }
            // Tail call/compound was captured into __tail by emit_block.
            if let Some(tmp) = names.stack.get("__tail").and_then(|s| s.last()).cloned() {
                let ret = self.ret_unbox(tmp.0);
                // Clone so the returned value owns its own share: `__tail` is
                // a cleanup(zz_release) local whose cleanup would otherwise
                // free the only share before the caller receives it.
                out.push_str(&format!("    return zz_clone({ret});\n"));
                return Some(());
            }
            // Pure leaf tail: emit directly (rarely reached).
            let val = self.emit_tail_value(e, names, out);
            let val = self.ret_unbox(val);
            out.push_str(&format!("    return zz_clone({val});\n"));
            return Some(());
        }
        // Trailing `:=`: the declared value is the function value.
        if let Some(Stmt::Decl { name, .. }) = block.stmts.last() {
            let n = name.name.clone();
            if let Some(val) = self.decl_tail_value(&n, names, out) {
                let val = self.ret_unbox(val);
                out.push_str(&format!("    return {val};\n"));
                return Some(());
            }
        }
        None
    }

    /// Emit a tail-position block: every statement but the last runs for
    /// side effects; the last yields the branch's `return` value.
    /// (`last_stmt_value` alone only looks at the final statement, so
    /// without this the leading statements of a multi-statement tail
    /// branch would be silently dropped from the generated C.)
    pub(crate) fn emit_tail_branch(&self, b: &Block, names: &mut NameCtx, out: &mut String) {
        // Lexical scope for the branch (same push/pop_scope discipline
        // as value blocks): shadowing declarations must not leak past
        // the branch braces.
        names.push_scope();
        let n = b.stmts.len();
        for stmt in &b.stmts[..n.saturating_sub(1)] {
            self.emit_stmt(stmt, names, out, false);
        }
        // NOTE: the tail statement is lowered here directly, NOT via
        // `last_stmt_value`: that helper serves callers that already
        // emitted the whole block (function/closure bodies, where a tail
        // call was captured into `__tail`). In a branch the last
        // statement was deliberately skipped above, so `__tail` lookup
        // would read a stale outer entry — and trailing `return` was
        // never handled at all (branches fell through to
        // `return zz_unit()`, silently dropping call results).
        match b.stmts.last() {
            Some(Stmt::Expr(e)) if matches!(e, Expr::If { .. }) => {
                self.emit_tail_expr(e, names, out);
            }
            Some(Stmt::Expr(e)) => {
                let val = self.emit_tail_value(e, names, out);
                let val = self.ret_unbox(val);
                out.push_str(&format!("        return zz_clone({val});\n"));
            }
            Some(Stmt::Return { value, .. }) => match value {
                Some(v) => {
                    let val = self.return_value(v, names, out);
                    out.push_str(&format!("        return {val};\n"));
                }
                None => out.push_str(&format!("        return {};\n", self.ret_unit())),
            },
            Some(Stmt::Decl { name, .. }) => {
                if let Some(val) = self.decl_tail_value(&name.name, names, out) {
                    let val = self.ret_unbox(val);
                    out.push_str(&format!("        return zz_clone({val});\n"));
                } else {
                    out.push_str(&format!("        return {};\n", self.ret_unit()));
                }
            }
            _ => {
                out.push_str(&format!("        return {};\n", self.ret_unit()));
            }
        }
        names.pop_scope();
    }

    /// Emit an expression in return position, emitting `return <val>;`.
    /// If/else tails return from each branch.
    pub(crate) fn emit_tail_expr(&self, e: &Expr, names: &mut NameCtx, out: &mut String) {
        match e {
            Expr::If {
                cond, then, els, ..
            } => {
                let c = self.emit_expr(cond, names, out);
                let c = box_scalar_operand(cond, names, &c);
                // Flat bool array reads emit a raw C bool (no zz_bool
                // boxing). Use it directly without zz_truthy().
                if c.starts_with("zz_") {
                    out.push_str(&format!("    if (zz_truthy({c})) {{\n"));
                } else {
                    out.push_str(&format!("    if ({c}) {{\n"));
                }
                self.emit_tail_branch(then, names, out);
                out.push_str("    } else {\n");
                if let Some(el) = els {
                    match el.as_ref() {
                        Expr::Block(b) => {
                            self.emit_tail_branch(b, names, out);
                        }
                        other => self.emit_tail_expr(other, names, out),
                    }
                } else {
                    out.push_str(&format!("        return {};\n", self.ret_unit()));
                }
                out.push_str("    }\n");
                // #350 / branch-join soundness: a variable may have been
                // reassigned in either branch, so literal-length knowledge
                // (`array_len`) is stale at the join point. Clearing here
                // mirrors the while-guard firewall
                // (expr.rs:1327) so `len(x)` at the join is a live read,
                // not a folded constant from an untaken branch.
                names.clear_array_lens();
            }
            _ => {
                let val = self.emit_tail_value(e, names, out);
                let val = self.ret_unbox(val);
                out.push_str(&format!("    return {val};\n"));
            }
        }
    }
}

/// Detect `obj.method(args)` calls on a plain local variable, mirroring the
/// VM compiler's mutating-method interception (which also handles the
/// `Field{obj: Ident}` shape). Returns `(object_name, method_name)`.
fn mutating_method_target(e: &Expr, names: &NameCtx) -> Option<(String, String)> {
    let Expr::Call { callee, .. } = e else {
        return None;
    };
    match callee.as_ref() {
        // `arr.push(x)` parsed as a two-part path where the head is a local.
        Expr::Path { parts, .. } if parts.len() == 2 => {
            let (obj, method) = (&parts[0], &parts[1]);
            names.lookup(obj).map(|_| (obj.clone(), method.clone()))
        }
        // `arr.push(x)` parsed as a field access on an identifier.
        Expr::Field { obj, name, .. } => match obj.as_ref() {
            Expr::Ident { name: obj_name, .. } => names
                .lookup(obj_name)
                .map(|_| (obj_name.clone(), name.clone())),
            _ => None,
        },
        _ => None,
    }
}

/// Detect `arr.push(...)` where `arr` is a flat (unboxed) array inside a
/// counted loop `for i in 0..N`. Returns `(array_name, element_ctype)`.
///
/// Any single-argument `push` on a flat array in a counted loop pre-reserves
/// capacity N once before the loop, removing the per-iteration grow guard.
/// The argument need not be the loop variable — `arr.push(1)` and
/// `arr.push(loop_var)` both benefit equally since we know the loop runs N
/// times and thus needs at most N elements.
/// `zz_vec_push`/`zz_vec_append` (and method-form `push`/`append`) return the
/// receiver handle unchanged in void context, so discarding them must not
/// release (the caller still owns the receiver).
fn callee_is_inplace_push(callee: &Expr) -> bool {
    match callee {
        Expr::Ident { name, .. } => matches!(name.as_str(), "zz_vec_push" | "zz_vec_append"),
        Expr::Path { parts, .. } => {
            matches!(
                parts.last().map(String::as_str),
                Some("push") | Some("append")
            )
        }
        Expr::Field { name, .. } => matches!(name.as_str(), "push" | "append"),
        _ => false,
    }
}

/// Decide whether a statement-position call result owns a refcounted
/// `zz_value` share that must be released when the result is discarded
/// (e.g. `f.write_chunk(...)`'s `Result` box). Scalars, unit, void and
/// unboxed-struct returns are raw C values with no `zz_value` to release.
fn stmt_call_needs_release(lowerer: &Lowerer, e: &Expr, names: &NameCtx) -> bool {
    let Expr::Call { callee, .. } = e else {
        return false;
    };
    if callee_is_inplace_push(callee) {
        return false;
    }
    let Some(ty) = lowerer.ty_at(names, e.span()) else {
        return false;
    };
    if matches!(
        ty,
        zz_checker::Type::Int
            | zz_checker::Type::Float
            | zz_checker::Type::Bool
            | zz_checker::Type::Unit
            | zz_checker::Type::Void
    ) {
        return false;
    }
    if let zz_checker::Type::Struct(sname, _) = ty {
        if lowerer.is_unboxed_struct(sname) {
            return false;
        }
    }
    // Everything else (Str, Array, Dict, Option, Result, File, Object, Func,
    // Range, Db, Bytes, Json, opaque handles, ...) owns a refcounted share.
    true
}

/// Detect `arr.push(loop_var)` where `arr` is a flat (unboxed) array and
/// `loop_var` is the loop variable. Returns `(array_name, element_ctype)`.
/// Receiver of a boxed (`zz_value`) array pushed once per loop iteration —
/// the method form `arr.push(x)` or the function form `vec.push(arr, x)`.
/// Returns the ZZ variable name so the counted-loop pre-reserve can emit
/// `zz_array_reserve` for it.
fn boxed_push_receiver(callee: &Expr, args: &[Expr], names: &NameCtx) -> Option<String> {
    let is_boxed_arr = |name: &str| names.lookup_type(name) == Some("zz_value");
    // Method form: `arr.push(x)` (parsed as a 2-part path or a Field).
    let method_recv = match callee {
        Expr::Path { parts, .. } if parts.len() == 2 && parts[1] == "push" => {
            Some(parts[0].clone())
        }
        Expr::Field { obj, name, .. } if name == "push" => match obj.as_ref() {
            Expr::Ident { name, .. } => Some(name.clone()),
            _ => None,
        },
        _ => None,
    };
    if let Some(recv) = method_recv {
        if args.len() == 1 && is_boxed_arr(&recv) {
            return Some(recv);
        }
        // Fall through: a 2-part path like `vec.push(arr, x)` also looks
        // like the method form (receiver `vec`), and is caught below.
    }
    // Function form: `vec.push(arr, x)` / `std.vec.push(arr, x)`.
    if let Expr::Path { parts, .. } = callee {
        if parts.last().is_some_and(|p| p == "push") && args.len() == 2 {
            if let Expr::Ident { name, .. } = &args[0] {
                if is_boxed_arr(name) {
                    return Some(name.clone());
                }
            }
        }
    }
    None
}

fn flat_push_receiver(
    callee: &Expr,
    args: &[Expr],
    _loop_var: &str,
    names: &NameCtx,
    lowerer: &Lowerer,
) -> Option<(String, String)> {
    // Only single-argument `push`.
    let [arg] = args else {
        return None;
    };
    // Receiver must be a flat array: resolve its C type and check.
    let (recv_name, recv_ctype) = match callee {
        // `arr.push(x)` parsed as a two-part path where the head is a local.
        Expr::Path { parts, .. } if parts.len() == 2 => {
            let name = &parts[0];
            let ctype = names.lookup_type(name).unwrap_or("");
            (name.clone(), ctype.to_string())
        }
        // `arr.push(x)` parsed as a field access on an identifier.
        Expr::Field { obj, name, .. } if name == "push" => match obj.as_ref() {
            Expr::Ident { name: obj_name, .. } => {
                let ctype = names.lookup_type(obj_name).unwrap_or("");
                (obj_name.clone(), ctype.to_string())
            }
            _ => return None,
        },
        _ => return None,
    };
    let _ = arg; // argument value doesn't matter for pre-reserve
    let is_flat = lowerer.scalar_array_from_ptr(&recv_ctype).is_some()
        || lowerer.flat_array_from_ptr(&recv_ctype).is_some();
    is_flat.then_some((recv_name, recv_ctype))
}

/// Match a single flat push statement in all three surface forms —
/// `arr.push(c)`, `vec.push(arr, c)`, `arr = vec.push(arr, c)` — returning the
/// receiver name, its pointer C type, and the pushed expression. Only scalar
/// flat arrays qualify (struct rows have no byte fill).
fn flat_fill_target<'a>(
    stmt: &'a Stmt,
    names: &NameCtx,
    lowerer: &Lowerer,
) -> Option<(String, String, &'a Expr)> {
    // `vec.push(arr, c)` — receiver is the first argument, not the callee.
    fn function_push<'a>(callee: &Expr, args: &'a [Expr]) -> Option<(&'a str, &'a Expr)> {
        let Expr::Path { parts, .. } = callee else {
            return None;
        };
        if parts.len() != 2 || parts[0] != "vec" || parts[1] != "push" || args.len() != 2 {
            return None;
        }
        let Expr::Ident { name, .. } = &args[0] else {
            return None;
        };
        Some((name.as_str(), &args[1]))
    }
    // Method form `arr.push(c)`: one argument, receiver from the callee path.
    fn method_push<'a>(
        callee: &Expr,
        args: &'a [Expr],
        names: &NameCtx,
        lowerer: &Lowerer,
    ) -> Option<(String, &'a Expr)> {
        let (recv, _ctype) = flat_push_receiver(callee, args, "", names, lowerer)?;
        Some((recv, args.first()?))
    }
    let (recv, value) = match stmt {
        Stmt::Expr(Expr::Call { callee, args, .. }) => {
            if let Some((name, value)) = function_push(callee, args) {
                (name.to_string(), value)
            } else {
                let (name, value) = method_push(callee, args, names, lowerer)?;
                (name, value)
            }
        }
        Stmt::Assign {
            target: Expr::Ident { name, .. },
            value: Expr::Call { callee, args, .. },
            ..
        } => {
            if let Some((recv, value)) = function_push(callee, args) {
                if recv != name {
                    return None;
                }
                (name.clone(), value)
            } else {
                let (recv, value) = method_push(callee, args, names, lowerer)?;
                if &recv != name {
                    return None;
                }
                (name.clone(), value)
            }
        }
        _ => return None,
    };
    let ctype = names.lookup_type(&recv)?.to_string();
    lowerer.scalar_array_from_ptr(&ctype)?;
    Some((recv, ctype, value))
}

/// True when `block` assigns the binding `name` itself
/// (`for k in 0..n { k = … }`, including inside nested blocks and closures).
///
/// The VM re-binds the loop variable every iteration, so a body assignment is
/// a write to a per-iteration copy. A C `for (int64_t v = …; …; v++)` instead
/// shares one variable with the body: `k = -1` would reset the counter (an
/// infinite loop at runtime) and `k = 0` would rewind it.
fn block_assigns_ident(block: &Block, name: &str) -> bool {
    struct AssignScan<'a> {
        name: &'a str,
        found: bool,
    }
    impl AstVisitor for AssignScan<'_> {
        fn visit_stmt(&mut self, stmt: &Stmt) -> VisitControl {
            if !self.found {
                let target = match stmt {
                    Stmt::Assign { target, .. } | Stmt::CompoundAssign { target, .. } => {
                        Some(target)
                    }
                    _ => None,
                };
                if let Some(Expr::Ident { name, .. }) = target {
                    self.found = name == self.name;
                }
            }
            if self.found {
                VisitControl::Skip
            } else {
                VisitControl::Recurse
            }
        }
    }
    let mut scan = AssignScan { name, found: false };
    scan.walk_block(block);
    scan.found
}

/// True when `block` declares a binding named `name` (`let name = ...` or
/// `const name = ...`), including inside nested blocks and closures. Used to
/// detect shadowing of the loop induction variable.
fn block_declares_ident(block: &Block, name: &str) -> bool {
    struct DeclScan<'a> {
        name: &'a str,
        found: bool,
    }
    impl AstVisitor for DeclScan<'_> {
        fn visit_stmt(&mut self, stmt: &Stmt) -> VisitControl {
            if !self.found {
                if let Stmt::Decl { name: ident, .. } = stmt {
                    self.found = ident.name == self.name;
                }
            }
            if self.found {
                VisitControl::Skip
            } else {
                VisitControl::Recurse
            }
        }
    }
    let mut scan = DeclScan { name, found: false };
    scan.walk_block(block);
    scan.found
}

/// True when `block` mutates or may-aliases `name`:
///   - `name` is the target of an assignment (`name = ...`, `name += ...`)
///   - `name` is passed as an argument to any call (conservative: may mutate)
///   - `name` is the receiver of a mutating method (`name.push(...)`)
///   - `name` is indexed for store (`name[...] = ...`)
///
/// Plain reads (`name[i]`, `len(name)`) do NOT trigger this — they are safe
/// for the read-pointer walk.
pub(crate) fn block_mutates_or_aliases_ident(block: &Block, name: &str) -> bool {
    struct MutScan<'a> {
        name: &'a str,
        found: bool,
    }
    impl AstVisitor for MutScan<'_> {
        fn visit_stmt(&mut self, stmt: &Stmt) -> VisitControl {
            if self.found {
                return VisitControl::Skip;
            }
            match stmt {
                Stmt::Assign { target, .. } | Stmt::CompoundAssign { target, .. } => {
                    if let Expr::Ident { name: n, .. } = target {
                        if n == self.name {
                            self.found = true;
                            return VisitControl::Skip;
                        }
                    }
                    // `arr[...] = ...` mutates `arr`.
                    if let Expr::Index { obj, .. } = target {
                        if let Expr::Ident { name: n, .. } = obj.as_ref() {
                            if n == self.name {
                                self.found = true;
                                return VisitControl::Skip;
                            }
                        }
                    }
                }
                Stmt::Expr(Expr::Call { callee, args, .. }) => {
                    // `len(arr)` is a pure getter — does not mutate `arr`.
                    let is_pure_len = matches!(
                        callee.as_ref(),
                        Expr::Ident { name, .. } if name == "len"
                    ) && args.len() == 1
                        && matches!(&args[0], Expr::Ident { name, .. } if name == self.name);
                    if is_pure_len {
                        return VisitControl::Recurse;
                    }
                    if mentions_ident(callee, self.name)
                        || args.iter().any(|a| mentions_ident(a, self.name))
                    {
                        self.found = true;
                        return VisitControl::Skip;
                    }
                    // Method-call receiver `name.push(...)`: callee is a
                    // Field/Path, check its mentions.
                    if let Expr::Field {
                        obj, name: mname, ..
                    } = callee.as_ref()
                    {
                        if mname == "push" {
                            if let Expr::Ident { name: n, .. } = obj.as_ref() {
                                if n == self.name {
                                    self.found = true;
                                    return VisitControl::Skip;
                                }
                            }
                        }
                    }
                }
                Stmt::Decl { name: ident, .. } if ident.name == self.name => {
                    self.found = true;
                    return VisitControl::Skip;
                }
                Stmt::Decl { .. } => {}
                _ => {}
            }
            VisitControl::Recurse
        }
        fn visit_expr(&mut self, e: &Expr) -> VisitControl {
            if self.found {
                return VisitControl::Skip;
            }
            if let Expr::Index { obj, .. } = e {
                if let Expr::Ident { name: n, .. } = obj.as_ref() {
                    if n == self.name {
                        // `name[i]` as a read is fine; as a store target it's
                        // caught by Stmt::Assign above. A bare index expr in
                        // statement position (e.g. `name[i];`) is a no-op read.
                        return VisitControl::Recurse;
                    }
                }
            }
            VisitControl::Recurse
        }
    }
    let mut scan = MutScan { name, found: false };
    scan.walk_block(block);
    scan.found
}

/// Byte value for a `memset` fill of `elem` with the constant `value`, or
/// `None` when the constant has no byte-uniform representation (any non-zero
/// int or float, string, struct…).
fn fill_byte(value: &Expr, ctype: &str) -> Option<u8> {
    let elem = ctype.strip_suffix(" *")?;
    match (elem, value) {
        ("bool", Expr::Bool { value, .. }) => Some(u8::from(*value)),
        ("int64_t", Expr::Int { value: 0, .. }) => Some(0),
        // `+0.0` only: `-0.0` compares equal but has a non-zero sign bit, so a
        // zero-byte fill would change the value (observable via `1.0 / x`).
        ("double", Expr::Float { value, .. }) if value.to_bits() == 0 => Some(0),
        _ => None,
    }
}

/// Find the integer value of a `const name = <literal>` or `let name = <literal>`
/// binding. Searches top-level declarations and the bodies of top-level functions
/// (including nested blocks).
pub(crate) fn find_const_value(stmts: &[Stmt], name: &str) -> Option<i64> {
    for stmt in stmts {
        match stmt {
            Stmt::Decl {
                ty: None,
                name: decl_name,
                value: Expr::Int { value, .. },
                ..
            } if decl_name.name == name => return Some(*value),
            Stmt::Func { body, .. } => {
                if let Some(v) = find_const_in_block(body, name) {
                    return Some(v);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_const_in_block(block: &Block, name: &str) -> Option<i64> {
    for stmt in &block.stmts {
        match stmt {
            Stmt::Decl {
                ty: None,
                name: decl_name,
                value: Expr::Int { value, .. },
                ..
            } if decl_name.name == name => return Some(*value),
            Stmt::For { body, .. } => {
                if let Some(v) = find_const_in_block(body, name) {
                    return Some(v);
                }
            }
            Stmt::Expr(e) => match e {
                Expr::If { then, els, .. } => {
                    if let Some(v) = find_const_in_block(then, name) {
                        return Some(v);
                    }
                    if let Some(el) = els {
                        if let Expr::Block(block) = &**el {
                            if let Some(v) = find_const_in_block(block, name) {
                                return Some(v);
                            }
                        }
                    }
                }
                Expr::Block(block) => {
                    if let Some(v) = find_const_in_block(block, name) {
                        return Some(v);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    None
}
