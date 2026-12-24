use std::sync::Arc;

use zz_frontend::ast::{BinOp, Block, Expr, FmtPart, ImportItem, Pattern, Stmt, TyKind};
use zz_frontend::span::Span;

use crate::env::{Env, EnvLink};
use crate::runtime::format::{format_value_with_spec, value_matches_lit};
use crate::runtime::ops::{
    eval_binary, eval_unary, fill_default_headers, get_index, is_embedded_value, object_field,
    set_index, set_object_field, slice_value,
};
use crate::runtime::{EvalError, Flow};
use crate::value::NativeFunc;
use crate::value::{FuncValue, ObjectValue, RangeValue, Value};

use super::Interp;

impl Interp {
    /// Canonical `std.*` spelling for a bare `module.func` name.
    /// Single source: `zz_checker::canonical_std_name`. Callers gate on
    /// module position so a local with the same head never rewrites.
    pub(crate) fn canonical_std_alias(name: &str) -> Option<String> {
        zz_checker::canonical_std_name(name)
    }

    pub(crate) fn run_stmt(&mut self, stmt: &Stmt) -> Result<Flow, EvalError> {
        match stmt {
            Stmt::Decl { name, value, .. } => match self.eval(value)? {
                Flow::Value(v) => {
                    self.env.define(&name.name, v.clone());
                    Ok(Flow::Value(v))
                }
                Flow::Return(v) => Ok(Flow::Return(v)),
                Flow::Break(span) => Ok(Flow::Break(span)),
                Flow::Continue(span) => Ok(Flow::Continue(span)),
                Flow::Yield(_) => Err(EvalError::yield_escape()),
            },
            Stmt::Import {
                path, alias, items, ..
            } => {
                // Record import alias: `import std.fs as f` maps `f → "std.fs"`.
                if path.len() >= 2 {
                    let module = path[1..].join(".");
                    let ns = alias
                        .clone()
                        .unwrap_or_else(|| path.last().cloned().unwrap_or_default());
                    if !items.is_empty() {
                        for item in items {
                            match item {
                                ImportItem::Named { name, alias, .. } => {
                                    let target = alias.clone().unwrap_or_else(|| name.clone());
                                    self.import_aliases
                                        .entry(target)
                                        .or_insert_with(|| format!("{ns}.{name}"));
                                }
                                ImportItem::Wildcard { .. } => {
                                    let prefix = format!("{ns}.");
                                    for key in self.funcs.keys().cloned().collect::<Vec<_>>() {
                                        if let Some(bare) = key.strip_prefix(&prefix) {
                                            if !bare.is_empty() && !bare.contains('.') {
                                                self.import_aliases
                                                    .entry(bare.to_string())
                                                    .or_insert(key);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        // Full-module import: `import std.fs as f` → `f → "std.fs"`
                        self.import_aliases.entry(ns.clone()).or_insert(module);
                    }
                }
                Ok(Flow::Value(Value::Unit))
            }
            Stmt::ExternBlock { .. } => Ok(Flow::Value(Value::Unit)),
            Stmt::Link { .. } => Ok(Flow::Value(Value::Unit)),
            Stmt::Func {
                name, params, body, ..
            } => {
                let fv = std::rc::Rc::new(FuncValue {
                    params: params.clone(),
                    body: Expr::Block(body.clone()),
                    env: self.env.clone(),
                    chunk: None,
                    chunk_defaults: Vec::new(),
                    // Named function: only `return` yields a value.
                    tail_value: false,
                });
                self.funcs.insert(name.join("."), std::rc::Rc::clone(&fv));
                self.funcs_version = self.funcs_version.wrapping_add(1);
                self.env.define(&name.join("."), Value::Func(fv));
                Ok(Flow::Value(Value::Unit))
            }
            Stmt::Return { value, .. } => match value {
                Some(e) => match self.eval(e)? {
                    Flow::Value(v) => Ok(Flow::Return(v)),
                    Flow::Return(v) => Ok(Flow::Return(v)),
                    Flow::Break(span) => Ok(Flow::Break(span)),
                    Flow::Continue(span) => Ok(Flow::Continue(span)),
                    Flow::Yield(_) => Err(EvalError::yield_escape()),
                },
                None => Ok(Flow::Return(Value::Unit)),
            },
            Stmt::Struct { name, fields, .. } => {
                // Copy-on-write: `make_mut` clones the map only when
                // shared (workers/servers hold an `Rc`); the common
                // unshared case mutates in place.
                Arc::make_mut(&mut self.structs).insert(
                    name.join("."),
                    fields.iter().map(|(n, _)| n.name.clone()).collect(),
                );
                Ok(Flow::Value(Value::Unit))
            }
            // Aliases erase at check time: nothing to register at runtime.
            Stmt::TypeAlias { .. } => Ok(Flow::Value(Value::Unit)),
            // Traits erase at check time: dispatch runs through the impl
            // methods registered as ordinary `Type.method` functions.
            Stmt::Trait { .. } => Ok(Flow::Value(Value::Unit)),
            // Enums register their variant names so qualified
            // construction (`Token.IntLit(1)`) resolves. Values are
            // plain `Object`s — no other runtime state needed.
            Stmt::Enum { name, variants, .. } => {
                Arc::make_mut(&mut self.enums).insert(
                    name.join("."),
                    variants
                        .iter()
                        .map(|(n, p)| (n.name.clone(), p.is_some()))
                        .collect(),
                );
                Ok(Flow::Value(Value::Unit))
            }
            Stmt::Impl { name, methods, .. } => {
                let type_name = name.join(".");
                for method in methods {
                    if let Stmt::Func {
                        name: mname,
                        params,
                        body,
                        ..
                    } = method
                    {
                        let full_name = format!("{}.{}", type_name, mname.join("."));
                        let fv = std::rc::Rc::new(FuncValue {
                            params: params.clone(),
                            body: Expr::Block(body.clone()),
                            env: self.env.clone(),
                            chunk: None,
                            chunk_defaults: Vec::new(),
                            // Impl method: named-function semantics.
                            tail_value: false,
                        });
                        self.funcs
                            .insert(full_name.clone(), std::rc::Rc::clone(&fv));
                        self.funcs_version = self.funcs_version.wrapping_add(1);
                        self.env.define(&full_name, Value::Func(fv));
                    }
                }
                Ok(Flow::Value(Value::Unit))
            }
            Stmt::For {
                vars, iter, body, ..
            } => {
                let it = self.eval(iter)?.into_value()?;
                match it {
                    Value::Array(items) => {
                        let mut result = Value::Unit;
                        let owned =
                            std::sync::Arc::try_unwrap(items).unwrap_or_else(|a| (*a).clone());
                        for item in owned {
                            let mut scope = Env::with_parent(&self.env);
                            if vars.len() == 2 {
                                // `for i, x in xs.enumerate()` — each item
                                // is a 2-tuple (index, element). `enumerate()`
                                // builds `Tuple` values while tuple literals
                                // evaluate to 2-element arrays — accept both.
                                let pair_vec: Option<Vec<Value>> = match item {
                                    Value::Tuple(pair) => Some((*pair).clone()),
                                    Value::Array(items) if items.len() == 2 => {
                                        Some((*items).clone())
                                    }
                                    _ => None,
                                };
                                match pair_vec {
                                    Some(mut pair) => {
                                        let second = pair.pop().unwrap();
                                        let first = pair.pop().unwrap();
                                        scope.define(&vars[0].name, first);
                                        scope.define(&vars[1].name, second);
                                    }
                                    None => {
                                        return Err(EvalError::new(
                                            "cannot unpack a non-pair value into 2 loop variables (expected `enumerate()` pairs)",
                                            iter.span(),
                                        ));
                                    }
                                }
                            } else {
                                scope.define(&vars[0].name, item);
                            }
                            let prev = std::mem::replace(&mut self.env, scope);
                            let flow = self.eval_block(body);
                            self.env = prev;
                            match flow? {
                                Flow::Value(v) => result = v,
                                Flow::Return(v) => return Ok(Flow::Return(v)),
                                Flow::Break(_) => break,
                                Flow::Continue(_) => {}
                                Flow::Yield(_) => return Err(EvalError::yield_escape()),
                            }
                        }
                        Ok(Flow::Value(result))
                    }
                    Value::Bytes(b) => {
                        let mut result = Value::Unit;
                        for byte in b.as_slice() {
                            let mut scope = Env::with_parent(&self.env);
                            scope.define(&vars[0].name, Value::Int(*byte as i64));
                            let prev = std::mem::replace(&mut self.env, scope);
                            let flow = self.eval_block(body);
                            self.env = prev;
                            match flow? {
                                Flow::Value(v) => result = v,
                                Flow::Return(v) => return Ok(Flow::Return(v)),
                                Flow::Break(_) => break,
                                Flow::Continue(_) => {}
                                Flow::Yield(_) => return Err(EvalError::yield_escape()),
                            }
                        }
                        Ok(Flow::Value(result))
                    }
                    Value::Range(r) => {
                        let (start, end, step) = (r.start, r.end, r.step);
                        let mut result = Value::Unit;
                        let mut i = start;
                        if step > 0 {
                            while i < end {
                                let mut scope = Env::with_parent(&self.env);
                                scope.define(&vars[0].name, Value::Int(i));
                                let prev = std::mem::replace(&mut self.env, scope);
                                let flow = self.eval_block(body);
                                self.env = prev;
                                match flow? {
                                    Flow::Value(v) => result = v,
                                    Flow::Return(v) => return Ok(Flow::Return(v)),
                                    Flow::Break(_) => break,
                                    Flow::Continue(_) => {}
                                    Flow::Yield(_) => return Err(EvalError::yield_escape()),
                                }
                                i += step;
                            }
                        } else {
                            while i > end {
                                let mut scope = Env::with_parent(&self.env);
                                scope.define(&vars[0].name, Value::Int(i));
                                let prev = std::mem::replace(&mut self.env, scope);
                                let flow = self.eval_block(body);
                                self.env = prev;
                                match flow? {
                                    Flow::Value(v) => result = v,
                                    Flow::Return(v) => return Ok(Flow::Return(v)),
                                    Flow::Break(_) => break,
                                    Flow::Continue(_) => {}
                                    Flow::Yield(_) => return Err(EvalError::yield_escape()),
                                }
                                i += step;
                            }
                        }
                        Ok(Flow::Value(result))
                    }
                    Value::Dict(pairs) => {
                        let mut result = Value::Unit;
                        let owned = std::sync::Arc::try_unwrap(pairs)
                            .map(crate::value::DictData::into_entries)
                            .unwrap_or_else(|a| a.entries().to_vec());
                        for (k, v) in owned {
                            let mut scope = Env::with_parent(&self.env);
                            if vars.len() == 2 {
                                scope.define(&vars[0].name, k);
                                scope.define(&vars[1].name, v);
                            } else {
                                scope.define(&vars[0].name, k);
                            }
                            let prev = std::mem::replace(&mut self.env, scope);
                            let flow = self.eval_block(body);
                            self.env = prev;
                            match flow? {
                                Flow::Value(v) => result = v,
                                Flow::Return(v) => return Ok(Flow::Return(v)),
                                Flow::Break(_) => break,
                                Flow::Continue(_) => {}
                                Flow::Yield(_) => return Err(EvalError::yield_escape()),
                            }
                        }
                        Ok(Flow::Value(result))
                    }
                    other => Err(EvalError::new(
                        format!("cannot iterate a value of type `{other}`"),
                        iter.span(),
                    )),
                }
            }
            Stmt::Break { span, .. } => Ok(Flow::Break(*span)),
            Stmt::Continue { span, .. } => Ok(Flow::Continue(*span)),
            Stmt::Defer { expr, span, .. } => {
                let closure = FuncValue {
                    params: vec![],
                    body: expr.as_ref().clone(),
                    env: self.env.clone(),
                    chunk: None,
                    chunk_defaults: Vec::new(),
                    // Deferred expression: value ignored.
                    tail_value: true,
                };
                match self.defer_stacks.last_mut() {
                    Some(stack) => {
                        stack.push(Value::Func(std::rc::Rc::new(closure)));
                    }
                    None => {
                        return Err(EvalError::new("`defer` outside of a function", *span));
                    }
                }
                Ok(Flow::Value(Value::Unit))
            }
            Stmt::Atomic { body, .. } => {
                // Phase 3: wrap with state lock acquisition/release.
                // For now, execute the body under no lock (locking added in VM phase).
                self.eval_block(body)
            }
            Stmt::Destructure { pat, value, .. } => {
                let v = self.eval(value)?.into_value()?;
                if !Self::match_pattern(pat, &v, &mut self.env) {
                    return Err(EvalError::new(
                        "destructuring pattern does not match value",
                        pat.span(),
                    ));
                }
                Ok(Flow::Value(Value::Unit))
            }
            Stmt::Assign { target, value, .. } => {
                // `_ = expr` — evaluate `expr` for effect, drop the value.
                // There is no storage for `_`, so just evaluate the RHS.
                if let Expr::Ident { name, .. } = target {
                    if name == "_" {
                        let _v = self.eval(value)?.into_value()?;
                        return Ok(Flow::Value(Value::Unit));
                    }
                }

                // Source order for stores (spec §7): the base/index
                // evaluate BEFORE the value. Plain names and paths have
                // no user code in the base, so they keep the shared
                // `assign_target` path.
                //
                // Move fusion (#242): self-reassignment and pure stores
                // take instead of cloning. Falls back (no-op) for
                // anything outside the fused shapes.
                if self.try_move_assign(target, value)? {
                    return Ok(Flow::Value(Value::Unit));
                }
                match target {
                    Expr::Index {
                        obj, index, span, ..
                    } => {
                        let mut objv = self.eval(obj)?.into_value()?;
                        let iv = self.eval(index)?.into_value()?;
                        let v = self.eval(value)?.into_value()?;
                        set_index(&mut objv, &iv, v, *span)?;
                        self.write_back(obj, objv)?;
                        Ok(Flow::Value(Value::Unit))
                    }
                    Expr::Field {
                        obj, name, span, ..
                    } => {
                        let mut objv = self.eval(obj)?.into_value()?;
                        let v = self.eval(value)?.into_value()?;
                        set_object_field(&mut objv, name, v, *span)?;
                        if let Expr::Ident { name, .. } = &**obj {
                            self.env.assign(name, objv);
                        }
                        Ok(Flow::Value(Value::Unit))
                    }
                    _ => {
                        let v = self.eval(value)?.into_value()?;
                        self.assign_target(target, v)?;
                        Ok(Flow::Value(Value::Unit))
                    }
                }
            }
            Stmt::CompoundAssign {
                target,
                op,
                value,
                span,
                ..
            } => {
                // Receiver first (read current), then the RHS — matching
                // the `tmp = recv; tmp = tmp OP rhs` lowering in the spec.
                // Each side evaluates exactly once.
                self.compound_assign_target(target, *op, value, *span)?;
                Ok(Flow::Value(Value::Unit))
            }
            Stmt::Expr(e) => {
                // Method call write-back: if `obj.method(args)` is called as a
                // statement, the return value (e.g. the new array from push/pop)
                // must be written back to `obj` so the mutation is visible.
                // Only intercept known mutating methods to avoid corrupting
                // non-mutating calls (e.g. `arr.len()` should not write back).
                if let Expr::Call {
                    callee,
                    args,
                    named,
                    ..
                } = e
                {
                    const MUTATING_METHODS: &[&str] =
                        &["push", "pop", "insert", "remove", "reverse", "sort"];

                    // Handle `arr.push(x)` — parsed as Path { parts: ["arr", "push"] }
                    if let Expr::Path {
                        parts, span: pspan, ..
                    } = callee.as_ref()
                    {
                        if parts.len() == 2 {
                            let method_name = &parts[1];
                            // A dotted stdlib native (`fs.append`,
                            // `fs.remove`, …) is a real call, not an
                            // array-method write-back on a variable.
                            let dotted = parts.join(".");
                            if zz_checker::lookup_std(&self.natives, &dotted).is_none()
                                && MUTATING_METHODS.contains(&method_name.as_str())
                            {
                                let obj_name = &parts[0];
                                let recv = self.resolve_path_value(parts, *pspan)?;
                                let f = self.lookup_method(&recv, method_name, *pspan)?;
                                let mut arg_vals = vec![recv];
                                for a in args {
                                    arg_vals.push(self.eval(a)?.into_value()?);
                                }
                                for (_, v) in named {
                                    arg_vals.push(self.eval(v)?.into_value()?);
                                }
                                let result = self.call(f, arg_vals, *pspan)?;
                                if !self.env.assign(obj_name, result) {
                                    return Err(EvalError::new(
                                        format!("undefined variable `{obj_name}`"),
                                        *pspan,
                                    ));
                                }
                                return Ok(Flow::Value(Value::Unit));
                            }
                        } else if parts.len() >= 3 {
                            // Chained receiver (`base.field.push(x)`,
                            // deeper chains alike): the method is the last
                            // segment, the receiver is everything before
                            // it. Call on the receiver value, then store
                            // back through the chain (any depth).
                            let method_name = parts.last().unwrap();
                            let dotted = parts.join(".");
                            if zz_checker::lookup_std(&self.natives, &dotted).is_none()
                                && MUTATING_METHODS.contains(&method_name.as_str())
                            {
                                let recv_parts = parts[..parts.len() - 1].to_vec();
                                let recv = self.resolve_path_value(&recv_parts, *pspan)?;
                                let f = self.lookup_method(&recv, method_name, *pspan)?;
                                let mut arg_vals = vec![recv];
                                for a in args {
                                    arg_vals.push(self.eval(a)?.into_value()?);
                                }
                                for (_, v) in named {
                                    arg_vals.push(self.eval(v)?.into_value()?);
                                }
                                let result = self.call(f, arg_vals, *pspan)?;
                                self.assign_path(&recv_parts, result, *pspan)?;
                                return Ok(Flow::Value(Value::Unit));
                            }
                        }
                        // Handle `vec.push(arr, x)` / `std.vec.push(arr, x)`
                        // as a bare statement: the result (new array) must be
                        // written back to `arr` so the mutation is visible.
                        // Mirrors the AOT void-context flat-push fast path.
                        // `vec.push`/`std.vec.push` are stdlib natives, so the
                        // existing method-write-back guard above skips them.
                        if ((parts.len() == 2 && parts[0] == "vec" && parts[1] == "push")
                            || (parts.len() == 3
                                && parts[0] == "std"
                                && parts[1] == "vec"
                                && parts[2] == "push"))
                            && args.len() == 2
                            && named.is_empty()
                        {
                            if let Expr::Ident { name: arr_name, .. } = &args[0] {
                                let recv = self.eval(&args[0])?.into_value()?;
                                let elem = self.eval(&args[1])?.into_value()?;
                                let f = self.resolve_path_value(parts, *pspan)?;
                                let arg_vals = vec![recv, elem];
                                let result = self.call(f, arg_vals, *pspan)?;
                                if !self.env.assign(arr_name, result) {
                                    return Err(EvalError::new(
                                        format!("undefined variable `{arr_name}`"),
                                        *pspan,
                                    ));
                                }
                                return Ok(Flow::Value(Value::Unit));
                            }
                        }
                    }
                    // Handle `obj.method(x)` — parsed as Field { obj, name }
                    if let Expr::Field {
                        obj: field_obj,
                        name: method_name,
                        ..
                    } = callee.as_ref()
                    {
                        if MUTATING_METHODS.contains(&method_name.as_str()) {
                            // One-level field receiver (`base.field.push(x)`):
                            // call on the field value, then store back into
                            // the base variable. Deeper chains keep the old
                            // evaluate-and-discard behavior (same quirk as
                            // `assign_target` for non-Ident roots).
                            if let Expr::Field {
                                obj: inner,
                                name: field,
                                ..
                            } = field_obj.as_ref()
                            {
                                if let Expr::Ident { name: base, .. } = inner.as_ref() {
                                    let recv = self.eval(field_obj)?.into_value()?;
                                    let f =
                                        self.lookup_method(&recv, method_name, field_obj.span())?;
                                    let mut arg_vals = vec![recv];
                                    for a in args {
                                        arg_vals.push(self.eval(a)?.into_value()?);
                                    }
                                    for (_, v) in named {
                                        arg_vals.push(self.eval(v)?.into_value()?);
                                    }
                                    let result = self.call(f, arg_vals, field_obj.span())?;
                                    let mut basev = self.eval(inner)?.into_value()?;
                                    set_object_field(&mut basev, field, result, field_obj.span())?;
                                    if !self.env.assign(base, basev) {
                                        return Err(EvalError::new(
                                            format!("undefined variable `{base}`"),
                                            field_obj.span(),
                                        ));
                                    }
                                    return Ok(Flow::Value(Value::Unit));
                                }
                            }
                            if let Expr::Ident { name, span, .. } = field_obj.as_ref() {
                                let recv = self.eval(field_obj)?.into_value()?;
                                let f = self.lookup_method(&recv, method_name, *span)?;
                                let mut arg_vals = vec![recv];
                                for a in args {
                                    arg_vals.push(self.eval(a)?.into_value()?);
                                }
                                for (_, v) in named {
                                    arg_vals.push(self.eval(v)?.into_value()?);
                                }
                                let result = self.call(f, arg_vals, *span)?;
                                if !self.env.assign(name, result) {
                                    return Err(EvalError::new(
                                        format!("undefined variable `{name}`"),
                                        *span,
                                    ));
                                }
                                return Ok(Flow::Value(Value::Unit));
                            }
                        }
                    }
                    // NOTE: the bare `append(arr, val)` builtin was removed —
                    // push is `vec.push(x, e)` or the method `x.push(e)`.
                }
                self.eval(e)
            }
        }
    }

    fn assign_target(&mut self, target: &Expr, value: Value) -> Result<(), EvalError> {
        match target {
            Expr::Ident { name, span, .. } => {
                if !self.env.assign(name, value) {
                    return Err(EvalError::new(
                        format!("undefined variable `{name}`"),
                        *span,
                    ));
                }
                Ok(())
            }
            Expr::Path { parts, span, .. } => self.assign_path(parts, value, *span),
            Expr::Field {
                obj, name, span, ..
            } => {
                // Source order: base, then value (spec §7).
                let mut objv = self.eval(obj)?.into_value()?;
                let v = value;
                set_object_field(&mut objv, name, v, *span)?;
                if let Expr::Ident { name, .. } = &**obj {
                    self.env.assign(name, objv);
                }
                Ok(())
            }
            Expr::Index {
                obj, index, span, ..
            } => {
                // Source order: base, index, then value (spec §7).
                let mut objv = self.eval(obj)?.into_value()?;
                let iv = self.eval(index)?.into_value()?;
                let v = value;
                set_index(&mut objv, &iv, v, *span)?;
                self.write_back(obj, objv)
            }
            other => Err(EvalError::new(
                "cannot assign to this expression".to_string(),
                other.span(),
            )),
        }
    }

    /// `target OP= rhs_expr` — like [`Self::assign_target`] but reads
    /// the current value first and applies `op` before storing. The
    /// receiver evaluates exactly once: it is loaded, then the RHS
    /// evaluates, then the result stores back into the same evaluated
    /// receiver — so `arr[i()] += f()` calls `i()` then `f()`, once
    /// each, matching the `tmp = recv; tmp = tmp OP rhs` lowering
    /// (receiver-first, left-to-right). Write-back rules (Ident-only
    /// field parents, `write_back` for index roots) mirror
    /// `assign_target` exactly — including its quirks — so `OP=`
    /// never diverges from `=` except for collapsing the double
    /// evaluation that textual expansion would perform.
    fn compound_assign_target(
        &mut self,
        target: &Expr,
        op: BinOp,
        rhs_expr: &Expr,
        span: Span,
    ) -> Result<(), EvalError> {
        match target {
            Expr::Ident {
                name, span: tspan, ..
            } => {
                let cur = self.env.get(name).ok_or_else(|| {
                    EvalError::new(format!("undefined variable `{name}`"), *tspan)
                })?;
                let rhs = self.eval(rhs_expr)?.into_value()?;
                let new = eval_binary(op, cur, rhs, span)?;
                if !self.env.assign(name, new) {
                    return Err(EvalError::new(
                        format!("undefined variable `{name}`"),
                        *tspan,
                    ));
                }
                Ok(())
            }
            Expr::Path {
                parts, span: pspan, ..
            } => {
                let cur = self.resolve_path_value(parts, *pspan)?;
                let rhs = self.eval(rhs_expr)?.into_value()?;
                let new = eval_binary(op, cur, rhs, span)?;
                self.assign_path(parts, new, *pspan)
            }
            Expr::Field {
                obj,
                name,
                span: fspan,
                ..
            } => {
                let mut objv = self.eval(obj)?.into_value()?;
                let cur = object_field(&objv, name, *fspan)?;
                let rhs = self.eval(rhs_expr)?.into_value()?;
                let new = eval_binary(op, cur, rhs, span)?;
                set_object_field(&mut objv, name, new, *fspan)?;
                if let Expr::Ident { name, .. } = &**obj {
                    self.env.assign(name, objv);
                }
                Ok(())
            }
            Expr::Index {
                obj,
                index,
                span: ispan,
                ..
            } => {
                let mut objv = self.eval(obj)?.into_value()?;
                let iv = self.eval(index)?.into_value()?;
                let cur = get_index(&objv, &iv, *ispan)?;
                let rhs = self.eval(rhs_expr)?.into_value()?;
                let new = eval_binary(op, cur, rhs, span)?;
                set_index(&mut objv, &iv, new, *ispan)?;
                self.write_back(obj, objv)
            }
            other => Err(EvalError::new(
                "cannot assign to this expression".to_string(),
                other.span(),
            )),
        }
    }

    pub(crate) fn assign_path(
        &mut self,
        parts: &[String],
        value: Value,
        span: Span,
    ) -> Result<(), EvalError> {
        let joined = parts.join(".");
        if self.env.get(&joined).is_some() {
            self.env.assign(&joined, value);
            return Ok(());
        }
        let root = &parts[0];
        let mut chain = vec![self
            .env
            .get(root)
            .ok_or_else(|| EvalError::new(format!("undefined variable `{joined}`"), span))?];
        for field in &parts[1..parts.len() - 1] {
            let next = object_field(chain.last().unwrap(), field, span)?;
            chain.push(next);
        }
        let last = parts.last().unwrap();
        set_object_field(chain.last_mut().unwrap(), last, value, span)?;
        for i in (1..chain.len()).rev() {
            let child = chain[i].clone();
            set_object_field(&mut chain[i - 1], &parts[i], child, span)?;
        }
        self.env.assign(root, chain[0].clone());
        Ok(())
    }

    /// Build a struct value from a literal, distributing flattened
    /// (promoted) fields into embedded sub-objects: `User{id: 1, age: 2}`
    /// fills `Base.id` from the leftover `id`. Mirrors the checker's
    /// flat-literal coverage rule; the type checker rejects ambiguous or
    /// incomplete literals before runtime sees them.
    pub(crate) fn build_struct_value(
        &mut self,
        sname: &str,
        given: &[(String, Expr)],
        span: Span,
        depth: usize,
    ) -> Result<ObjectValue, EvalError> {
        if depth > 32 {
            return Err(EvalError::new(
                format!("struct `{sname}` is embedded too deeply (possible cycle)"),
                span,
            ));
        }
        // Selective-import alias (miss-only): bare `Product` from
        // `import m(Product)` resolves to `m.Product`. Mirrors the
        // Ident fallback in `eval`.
        let resolved;
        let lookup = if self.structs.contains_key(sname) {
            sname
        } else if let Some(qualified) = self.import_aliases.get(sname) {
            resolved = qualified.clone();
            resolved.as_str()
        } else {
            return Err(EvalError::new(format!("unknown struct `{sname}`"), span));
        };
        let Some(layout) = self.structs.get(lookup).cloned() else {
            return Err(EvalError::new(format!("unknown struct `{sname}`"), span));
        };
        // Leftovers: given fields that are not direct fields of this
        // struct — candidates for embedded sub-objects.
        let leftovers: Vec<(String, Expr)> = given
            .iter()
            .filter(|(n, _)| !layout.contains(n))
            .cloned()
            .collect();
        let mut out: Vec<(std::sync::Arc<str>, Value)> = Vec::with_capacity(layout.len());
        for fname in &layout {
            if let Some((_, expr)) = given.iter().find(|(n, _)| &**n == fname) {
                out.push((
                    std::sync::Arc::from(fname.as_str()),
                    self.eval(expr)?.into_value()?,
                ));
            } else if let Some(inner_name) =
                crate::runtime::ops::embedded_layout_name(&self.structs, fname)
            {
                let inner = self.build_struct_value(&inner_name, &leftovers, span, depth + 1)?;
                out.push((
                    std::sync::Arc::from(fname.as_str()),
                    Value::Object(std::sync::Arc::new(inner)),
                ));
            } else {
                return Err(EvalError::new(
                    format!("missing field `{fname}` in struct literal"),
                    span,
                ));
            }
        }
        Ok(ObjectValue {
            name: sname.to_string(),
            fields: out,
        })
    }

    /// Canonical enum name: a selectively-imported bare name resolves
    /// to its qualified form (`Token` → `shapes.Token`), mirroring the
    /// struct miss-only fallback in [`Interp::build_struct_value`].
    pub(crate) fn canonical_enum_name(&self, name: &str) -> String {
        if self.enums.contains_key(name) {
            return name.to_string();
        }
        if let Some(qualified) = self.import_aliases.get(name) {
            if self.enums.contains_key(qualified) {
                return qualified.clone();
            }
        }
        name.to_string()
    }

    /// Build an enum variant value (`Token.IntLit(1)` → qualified
    /// `Object`). The checker guarantees arity; a defensive error
    /// remains for hand-built ASTs (REPL paths that skip checking).
    pub(crate) fn eval_enum_construction(
        &mut self,
        enum_name: &str,
        variant: &str,
        args: &[Expr],
        named: &[(zz_frontend::ast::Ident, Expr)],
        span: Span,
    ) -> Result<Value, EvalError> {
        let variants = self.enums.get(enum_name).cloned().unwrap_or_default();
        let has_payload = match variants.iter().find(|(v, _)| v == variant) {
            Some((_, has)) => *has,
            None => {
                return Err(EvalError::new(
                    format!("unknown variant `{variant}` for enum `{enum_name}`"),
                    span,
                ));
            }
        };
        // Arity is a checker error; the runtime keeps a defensive gate
        // so unchecked paths never silently build a wrong-shaped value.
        if has_payload && args.is_empty() && named.is_empty() {
            return Err(EvalError::new(
                format!(
                    "variant `{enum_name}.{variant}` holds a value: construct it as `{enum_name}.{variant}(...)`"
                ),
                span,
            ));
        }
        if !has_payload && (!args.is_empty() || !named.is_empty()) {
            return Err(EvalError::new(
                format!("variant `{enum_name}.{variant}` takes no arguments"),
                span,
            ));
        }
        // Payload presence is structural: 0 args = unit variant, N args =
        // N payload fields. Arity mismatches are checker errors; here a
        // wrong count is never silently dropped.
        let mut fields: Vec<(std::sync::Arc<str>, Value)> = Vec::with_capacity(args.len());
        for (i, arg) in args.iter().enumerate() {
            // Single-field variants keep the classic field name "value";
            // multi-field variants use "value0", "value1", ...
            let name = if args.len() == 1 {
                std::sync::Arc::from("value")
            } else {
                std::sync::Arc::from(format!("value{i}"))
            };
            fields.push((name, self.eval(arg)?.into_value()?));
        }
        Ok(Value::Object(std::sync::Arc::new(ObjectValue {
            name: format!("{enum_name}.{variant}"),
            fields,
        })))
    }

    pub(crate) fn resolve_path_value(
        &self,
        parts: &[String],
        span: Span,
    ) -> Result<Value, EvalError> {
        // Canonical `std.*` seeds only: try the name as-written first
        // (covers orphans like `option.unwrap`, user definitions, and
        // import-copied `ns.*` keys, which have no canonical form), then
        // the canonical spelling when the head has NO local binding. A
        // handle variable named `db` (`db := sqlz.open(..)`) falls
        // through to the value path below untouched.
        let raw = parts.join(".");
        let name = match Self::canonical_std_alias(&raw) {
            Some(canon)
                if !parts.is_empty()
                    && self.env.get(&parts[0]).is_none()
                    && self.env.get(&raw).is_none()
                    && !self.funcs.contains_key(&raw)
                    && !self.natives.contains_key(&raw)
                    && (self.funcs.contains_key(&canon) || self.natives.contains_key(&canon)) =>
            {
                canon
            }
            _ => raw,
        };
        if let Some(v) = self.env.get(&name) {
            return Ok(v);
        }
        if let Some(entry) = zz_checker::lookup_std(&self.natives, &name) {
            return Ok(Value::Native(Box::new(NativeFunc {
                name,
                arity: entry.arity,
            })));
        }
        if let Some(fv) = zz_checker::lookup_std(&self.funcs, &name) {
            return Ok(Value::Func(std::rc::Rc::clone(fv)));
        }
        // C-only plugins (direct dlsym, no Rust shim): same lazy value.
        if let Some(nv) = crate::c_abi::native_value(&name) {
            return Ok(nv);
        }
        // Import alias resolution for path values: `f.write` → `std.fs.write`
        // when `f` is an import alias (`import std.fs as f`).
        if parts.len() >= 2 {
            if let Some(canon) = self.import_aliases.get(&parts[0]) {
                let alias_resolved = format!("{}.{}", canon, parts[1..].join("."));
                if let Some(fv) = zz_checker::lookup_std(&self.funcs, &alias_resolved) {
                    return Ok(Value::Func(std::rc::Rc::clone(fv)));
                }
                if let Some(entry) = zz_checker::lookup_std(&self.natives, &alias_resolved) {
                    return Ok(Value::Native(Box::new(NativeFunc {
                        name: alias_resolved,
                        arity: entry.arity,
                    })));
                }
            }
        }
        if let Some(mut v) = self.env.get(&parts[0]) {
            for field in &parts[1..] {
                v = object_field(&v, field, span)?;
            }
            return Ok(v);
        }
        Err(EvalError::new(format!("undefined variable `{name}`"), span))
    }

    fn lookup_callable(&self, name: &str, span: Span) -> Result<Value, EvalError> {
        // Canonical `std.*` seeds only: as-written first (orphans, user
        // definitions, import copies), then the canonical spelling.
        // Same head rule as `resolve_path_value`: locals win, module
        // position may rewrite.
        let raw_head = name.split('.').next().unwrap_or(name);
        let owned;
        let name = match Self::canonical_std_alias(name) {
            Some(canon)
                if self.env.get(raw_head).is_none()
                    && self.env.get(name).is_none()
                    && !self.funcs.contains_key(name)
                    && !self.natives.contains_key(name)
                    && (self.funcs.contains_key(&canon) || self.natives.contains_key(&canon)) =>
            {
                owned = canon;
                &owned
            }
            _ => name,
        };
        if let Some(v) = self.env.get(name) {
            return Ok(v);
        }
        if let Some(entry) = zz_checker::lookup_std(&self.natives, name) {
            return Ok(Value::Native(Box::new(NativeFunc {
                name: name.to_string(),
                arity: entry.arity,
            })));
        }
        if let Some(fv) = zz_checker::lookup_std(&self.funcs, name) {
            return Ok(Value::Func(std::rc::Rc::clone(fv)));
        }
        // C-only plugins (direct dlsym, no Rust shim): same lazy value.
        if let Some(nv) = crate::c_abi::native_value(name) {
            return Ok(nv);
        }
        Err(EvalError::new(
            format!(
                "undefined method `{name}` (parts: {:?})",
                name.split('.').collect::<Vec<_>>()
            ),
            span,
        ))
    }

    pub(crate) fn lookup_method(
        &self,
        recv: &Value,
        method: &str,
        span: Span,
    ) -> Result<Value, EvalError> {
        self.lookup_method_recv(recv, method, span).map(|(f, _)| f)
    }

    /// Like [`Interp::lookup_method`], but also returns the effective
    /// receiver: for methods promoted from an embedded struct, the embedded
    /// value itself (so `Base.area` receives a `Base`, not the outer `User`).
    pub(crate) fn lookup_method_recv(
        &self,
        recv: &Value,
        method: &str,
        span: Span,
    ) -> Result<(Value, Value), EvalError> {
        // Dot-call order mirrors the checker's: a named receiver's own
        // `impl` method (`{Type}.{method}`) wins over a same-named
        // receiver-implicit free function (#500). `w.get()` therefore
        // reaches `W.get`, while the free `get(w)` stays reachable by
        // name. Non-named receivers keep the free-function-first order.
        if let Value::Object(o) = recv {
            if let Ok(f) = self.lookup_callable(&format!("{}.{}", o.name, method), span) {
                return Ok((f, recv.clone()));
            }
            // Enum values are named `{Enum}.{Variant}` (see
            // `eval_enum_construction`), so an `impl` method on the enum is
            // registered under the *enum's* name, not the variant's.
            if let Some((nombre, variant)) = o.name.rsplit_once('.') {
                let names_variant = self
                    .enums
                    .get(nombre)
                    .is_some_and(|vs| vs.iter().any(|(v, _)| v == variant));
                if names_variant {
                    if let Ok(f) = self.lookup_callable(&format!("{nombre}.{method}"), span) {
                        return Ok((f, recv.clone()));
                    }
                }
            }
        }
        if let Ok(f) = self.lookup_callable(method, span) {
            return Ok((f, recv.clone()));
        }
        if let Some(ns) = recv.method_namespace() {
            if let Ok(f) = self.lookup_callable(&format!("{ns}.{method}"), span) {
                return Ok((f, recv.clone()));
            }
            // NOTE: the old `db.*` fallback for `sqlz` handles was removed
            // — `sqlz` is canonical.
        }
        if let Value::Object(o) = recv {
            // Try namespace.method (cross-module)
            if let Some((ns, _)) = o.name.rsplit_once('.') {
                if let Ok(f) = self.lookup_callable(&format!("{ns}.{method}"), span) {
                    return Ok((f, recv.clone()));
                }
            }
            // Embedded promotion: search embedded values transitively for
            // the method. The embedded value becomes the receiver.
            for (fname, child) in &o.fields {
                if is_embedded_value(fname, child) {
                    if let Ok((f, r)) = self.lookup_method_recv(child, method, span) {
                        return Ok((f, r));
                    }
                }
            }
        }
        Err(EvalError::new(format!("undefined method `{method}`"), span))
    }

    /// Receiver key for conversion lookup (`str`, `vec`, struct name, ...).
    fn convert_recv_key(recv: &Value) -> Option<String> {
        match recv {
            Value::Str(_) => Some("str".to_string()),
            Value::Array(_) => Some("vec".to_string()),
            Value::Option(_) => Some("option".to_string()),
            Value::Result(_) => Some("result".to_string()),
            Value::Int(_) => Some("int".to_string()),
            Value::Float(_) => Some("float".to_string()),
            Value::Bool(_) => Some("bool".to_string()),
            Value::Object(o) => Some(o.name.clone()),
            _ => recv.method_namespace(),
        }
    }

    /// V1 `try` error conversion: single `Type.convert_to_*` candidate for the
    /// error source type is called; zero candidates propagate unchanged.
    fn try_convert_err(&mut self, err: Value, span: Span) -> Result<Value, EvalError> {
        let Some(key) = Self::convert_recv_key(&err) else {
            return Ok(err);
        };
        let prefix = format!("{key}.convert_to_");
        let mut hits: Vec<(String, Value)> = Vec::new();
        // Bare (same-module) keys first, then namespaced cross-module keys.
        // Iterate by ref: cloning the whole funcs map per error conversion is
        // O(F) memory + time; a ref iteration is O(1) extra space.
        for (name, fv) in &self.funcs {
            if name.starts_with(&prefix) {
                hits.push((name.clone(), Value::Func(std::rc::Rc::clone(fv))));
            }
        }
        if hits.is_empty() {
            // Cross-module structs register as `ns.Type.convert_to_X`.
            let suffix = format!(".{prefix}");
            for (name, fv) in &self.funcs {
                if name.contains(&suffix)
                    || name
                        .split('.')
                        .skip(1)
                        .collect::<Vec<_>>()
                        .join(".")
                        .starts_with(&prefix)
                {
                    hits.push((name.clone(), Value::Func(std::rc::Rc::clone(fv))));
                }
            }
        }
        match hits.len() {
            0 => Ok(err),
            1 => {
                let (_, f) = hits.into_iter().next().unwrap();
                self.call(f, vec![err], span)
            }
            // Checker rejects ambiguous converts at compile time; if one slips
            // through (multi-module), fail loudly instead of picking randomly.
            _ => Err(EvalError::new(
                format!(
                    "ambiguous conversion for error value ({} candidates)",
                    hits.len()
                ),
                span,
            )),
        }
    }

    fn write_back(&mut self, target: &Expr, new_value: Value) -> Result<(), EvalError> {
        match target {
            Expr::Ident { name, span, .. } => {
                if !self.env.assign(name, new_value) {
                    return Err(EvalError::new(
                        format!("undefined variable `{name}`"),
                        *span,
                    ));
                }
                Ok(())
            }
            Expr::Path { parts, span, .. } => {
                let joined = parts.join(".");
                if self.env.get(&joined).is_some() {
                    self.env.assign(&joined, new_value);
                    return Ok(());
                }
                let root = &parts[0];
                let mut chain = vec![self.env.get(root).ok_or_else(|| {
                    EvalError::new(format!("undefined variable `{joined}`"), *span)
                })?];
                for field in &parts[1..parts.len() - 1] {
                    let next = object_field(chain.last().unwrap(), field, *span)?;
                    chain.push(next);
                }
                let last = parts.last().unwrap();
                set_object_field(chain.last_mut().unwrap(), last, new_value, *span)?;
                for i in (1..chain.len()).rev() {
                    let child = chain[i].clone();
                    set_object_field(&mut chain[i - 1], &parts[i], child, *span)?;
                }
                self.env.assign(root, chain[0].clone());
                Ok(())
            }
            Expr::Field {
                obj, name, span, ..
            } => {
                let mut objv = self.eval(obj)?.into_value()?;
                set_object_field(&mut objv, name, new_value, *span)?;
                self.write_back(obj, objv)
            }
            Expr::Index {
                obj, index, span, ..
            } => {
                // Chained index store (`m[0][0] = v`): store the mutated
                // inner container back into its home and recurse to the
                // root binding. Re-evaluates index/obj, mirroring the
                // bytecode compiler's write-back (receivers with side
                // effects evaluate twice on both engines).
                //
                // Take path: when `obj` is a direct home (Ident), take it
                // from env, mutate in place (no container clone), and
                // restore — avoiding the O(n) deep copy of the outer
                // container on every inner write. Index is evaluated before
                // the take (source order), so a receiver with side effects
                // still observes the live binding.
                if let Expr::Ident { name, .. } = obj.as_ref() {
                    if self.env.owner_link(name).is_some() {
                        let iv = self.eval(index)?.into_value()?;
                        let mut taken = match self.env.take(name) {
                            Some(v) => v,
                            None => {
                                return Err(EvalError::new(
                                    format!("undefined variable `{name}`"),
                                    *span,
                                ));
                            }
                        };
                        let res = set_index(&mut taken, &iv, new_value, *span);
                        match self.env.try_assign(name, taken) {
                            Ok(()) => res?,
                            Err(_) => {
                                return Err(EvalError::new(
                                    "internal error: fused index write-back missed its binding"
                                        .to_string(),
                                    *span,
                                ));
                            }
                        }
                        return Ok(());
                    }
                }
                // Generic clone-based path (fallback).
                let iv = self.eval(index)?.into_value()?;
                let mut objv = self.eval(obj)?.into_value()?;
                set_index(&mut objv, &iv, new_value, *span)?;
                self.write_back(obj, objv)
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn eval(&mut self, expr: &Expr) -> Result<Flow, EvalError> {
        match expr {
            Expr::Int { value, .. } => Ok(Flow::Value(Value::Int(*value))),
            Expr::Float { value, .. } => Ok(Flow::Value(Value::Float(*value))),
            Expr::Str { value, .. } => Ok(Flow::Value(Value::Str(value.clone().into()))),
            Expr::Bool { value, .. } => Ok(Flow::Value(Value::Bool(*value))),
            Expr::Ident { name, span, .. } => {
                if let Some(v) = self.env.get(name) {
                    return Ok(Flow::Value(v));
                }
                if let Some(fv) = zz_checker::lookup_std(&self.funcs, name) {
                    return Ok(Flow::Value(Value::Func(std::rc::Rc::clone(fv))));
                }
                if let Some(entry) = zz_checker::lookup_std(&self.natives, name) {
                    return Ok(Flow::Value(Value::Native(Box::new(NativeFunc {
                        name: name.clone(),
                        arity: entry.arity,
                    }))));
                }
                // C-only plugins (direct dlsym, no Rust shim): same lazy value.
                if let Some(nv) = crate::c_abi::native_value(name) {
                    return Ok(Flow::Value(nv));
                }
                // Selective-import alias (miss-only): `squared` from
                // `import m(squared)` resolves to `m.squared`. Locals,
                // seed entries and Decls all took precedence above; this
                // path exists for generics, which have no value binding.
                if let Some(qualified) = self.import_aliases.get(name).cloned() {
                    let parts: Vec<String> = qualified.split('.').map(str::to_string).collect();
                    return self.resolve_path_value(&parts, *span).map(Flow::Value);
                }
                Err(EvalError::new(
                    format!("undefined variable `{name}`"),
                    *span,
                ))
            }
            Expr::Fmt { parts, .. } => {
                // Pre-size the buffer from static segments so formatting is a
                // single allocation in the common case (dynamic parts append
                // into the same buffer — one builder, no temporaries).
                let reserve: usize = parts
                    .iter()
                    .map(|part| match part {
                        FmtPart::Text(t) => t.len(),
                        FmtPart::Expr(_, _) => 16,
                    })
                    .sum();
                let mut out = String::with_capacity(reserve);
                for part in parts {
                    match part {
                        FmtPart::Text(t) => out.push_str(t),
                        FmtPart::Expr(e, fmt) => {
                            let v = self.eval(e)?.into_value()?;
                            match fmt {
                                Some(spec) => out.push_str(&format_value_with_spec(&v, spec)),
                                // Display semantics: auto-unwrap Option so
                                // interpolation never shows `.some(...)`.
                                None => out.push_str(&v.to_display_string()),
                            }
                        }
                    }
                }
                Ok(Flow::Value(Value::Str(out.into())))
            }
            Expr::Path { parts, span, .. } => {
                // Unit-variant value (`Token.Eof`): resolve against the
                // enum table before the value lookup (which would report
                // "undefined variable" for a type name).
                if parts.len() >= 2 {
                    let enum_head = parts[..parts.len() - 1].join(".");
                    let canonical_head = self.canonical_enum_name(&enum_head);
                    // Miss-only: a shadowing value keeps its meaning.
                    let head_is_value =
                        self.env.get(&enum_head).is_some() || self.funcs.contains_key(&enum_head);
                    if !head_is_value && self.enums.contains_key(&canonical_head) {
                        let variant = parts.last().cloned().unwrap_or_default();
                        return self
                            .eval_enum_construction(&canonical_head, &variant, &[], &[], *span)
                            .map(Flow::Value);
                    }
                }
                self.resolve_path_value(parts, *span).map(Flow::Value)
            }
            Expr::Paren { expr, .. } => self.eval(expr),
            Expr::Unary { op, expr, span, .. } => {
                let v = self.eval(expr)?.into_value()?;
                eval_unary(*op, v, *span).map(Flow::Value)
            }
            Expr::Binary {
                op,
                left,
                right,
                span,
                ..
            } => {
                match op {
                    BinOp::And => {
                        let l = self.eval(left)?.into_value()?;
                        if !l.is_truthy() {
                            return Ok(Flow::Value(Value::Bool(false)));
                        }
                        let r = self.eval(right)?.into_value()?;
                        return Ok(Flow::Value(Value::Bool(r.is_truthy())));
                    }
                    BinOp::Or => {
                        let l = self.eval(left)?.into_value()?;
                        if l.is_truthy() {
                            return Ok(Flow::Value(Value::Bool(true)));
                        }
                        let r = self.eval(right)?.into_value()?;
                        return Ok(Flow::Value(Value::Bool(r.is_truthy())));
                    }
                    BinOp::Elvis => {
                        let l = self.eval(left)?.into_value()?;
                        match l {
                            Value::Option(Some(v)) => return Ok(Flow::Value(*v)),
                            Value::Option(None) => {}
                            Value::Result(r) => {
                                if let Ok(v) = &*r {
                                    return Ok(Flow::Value(v.clone()));
                                }
                            }

                            other => {
                                return Ok(Flow::Value(other));
                            }
                        }
                        let r = self.eval(right)?.into_value()?;
                        return Ok(Flow::Value(r));
                    }
                    _ => {}
                }
                let l = self.eval(left)?.into_value()?;
                let r = self.eval(right)?.into_value()?;
                eval_binary(*op, l, r, *span).map(Flow::Value)
            }
            Expr::Call {
                callee,
                args,
                named,
                span,
                ..
            } => {
                if let Expr::Path {
                    parts, span: pspan, ..
                } = callee.as_ref()
                {
                    if parts.len() >= 2 {
                        let joined = parts.join(".");
                        let is_direct = self.env.get(&joined).is_some()
                            || zz_checker::lookup_std(&self.funcs, &joined).is_some()
                            || zz_checker::lookup_std(&self.natives, &joined).is_some();
                        // Enum construction (`Token.IntLit(1)`) builds a
                        // qualified `Object` value — no function involved.
                        // Yields to real functions/values on collision
                        // (mirrors the checker's miss-only rule: a local
                        // or function shadowing the head keeps its meaning,
                        // so checked and unchecked engines agree).
                        let enum_head = parts[..parts.len() - 1].join(".");
                        let canonical_head = self.canonical_enum_name(&enum_head);
                        let head_is_value = self.env.get(&enum_head).is_some()
                            || self.funcs.contains_key(&enum_head);
                        if !is_direct && !head_is_value && self.enums.contains_key(&canonical_head)
                        {
                            let variant = parts.last().cloned().unwrap_or_default();
                            return self
                                .eval_enum_construction(
                                    &canonical_head,
                                    &variant,
                                    args,
                                    named,
                                    *span,
                                )
                                .map(Flow::Value);
                        }
                        // Method on an inline unit variant
                        // (`Token.Eof.is_eof()`): construct the receiver,
                        // then dispatch as a method call. Payload variants
                        // can't chain (ambiguous) — the checker rejects
                        // them with a bind-first hint.
                        if !is_direct && parts.len() >= 3 {
                            let enum_head2 = parts[..parts.len() - 2].join(".");
                            let canonical_head2 = self.canonical_enum_name(&enum_head2);
                            // Same shadowing rule as construction above.
                            let head2_is_value = self.env.get(&enum_head2).is_some()
                                || self.funcs.contains_key(&enum_head2);
                            if !head2_is_value
                                && self.enums.contains_key(&canonical_head2)
                                && self.resolve_path_value(parts, *pspan).is_err()
                            {
                                let variant2 = parts[parts.len() - 2].clone();
                                let method = parts.last().cloned().unwrap_or_default();
                                let is_unit = self
                                    .enums
                                    .get(&canonical_head2)
                                    .and_then(|vs| {
                                        vs.iter().find(|(v, _)| v == &variant2).map(|(_, h)| *h)
                                    })
                                    .is_some_and(|has| !has);
                                if is_unit {
                                    let recv = self.eval_enum_construction(
                                        &canonical_head2,
                                        &variant2,
                                        &[],
                                        &[],
                                        *pspan,
                                    )?;
                                    let (f, recv) =
                                        self.lookup_method_recv(&recv, &method, *span)?;
                                    let mut arg_vals = vec![recv];
                                    for a in args {
                                        arg_vals.push(self.eval(a)?.into_value()?);
                                    }
                                    return self.call(f, arg_vals, *span).map(Flow::Value);
                                }
                            }
                        }
                        if !is_direct && self.resolve_path_value(parts, *pspan).is_err() {
                            let method = parts.last().unwrap();
                            let recv =
                                self.resolve_path_value(&parts[..parts.len() - 1], *pspan)?;
                            let (f, recv) = self.lookup_method_recv(&recv, method, *pspan)?;
                            let mut arg_vals = vec![recv];
                            for a in args {
                                arg_vals.push(self.eval(a)?.into_value()?);
                            }
                            return self.call(f, arg_vals, *span).map(Flow::Value);
                        }
                    }
                }
                if let Expr::Field {
                    obj,
                    name,
                    span: fspan,
                    ..
                } = callee.as_ref()
                {
                    let recv = self.eval(obj)?.into_value()?;
                    let (f, recv) = self.lookup_method_recv(&recv, name, *fspan)?;
                    let mut arg_vals = vec![recv];
                    for a in args {
                        arg_vals.push(self.eval(a)?.into_value()?);
                    }
                    return self.call(f, arg_vals, *span).map(Flow::Value);
                }
                // Variadic print/println: unshadowed calls with 0 or >=2
                // args expand to `__zz_io_print_args([args...], " ",
                // newline)` at the call site, preserving space-separated
                // output and zero-arg newline. 1-arg calls keep going
                // through the pure-ZZ body.
                let callee_name = match callee.as_ref() {
                    Expr::Ident { name, .. } => Some(name.as_str()),
                    Expr::Path { parts, .. } if parts.len() == 1 => Some(parts[0].as_str()),
                    _ => None,
                };
                let is_variadic_print_call = callee_name
                    .is_some_and(|cn| matches!(cn, "print" | "println"))
                    && (args.len() + named.len() == 0 || args.len() + named.len() >= 2)
                    && callee_name.is_some_and(|cn| self.env.get(cn).is_none());
                if is_variadic_print_call {
                    // Literal fast path: when all args are string literals,
                    // join them at eval time and emit a single
                    // `__zz_io_stdout_write(joined)` instead of building an
                    // array and calling `__zz_io_print_args`.
                    let all_str_lits = args
                        .iter()
                        .chain(named.iter().map(|(_, v)| v))
                        .all(|a| matches!(a, Expr::Str { .. }));
                    if all_str_lits {
                        let is_println = callee_name.unwrap() == "println";
                        let joined: String = args
                            .iter()
                            .filter_map(|a| match a {
                                Expr::Str { value, .. } => Some(value.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join(" ");
                        let final_str = if is_println {
                            format!("{joined}\n")
                        } else {
                            joined
                        };
                        let entry = self
                            .natives
                            .get("__zz_io_stdout_write")
                            .copied()
                            .ok_or_else(|| {
                                EvalError::new(
                                    "internal native __zz_io_stdout_write not found",
                                    *span,
                                )
                            })?;
                        let nf = Value::Native(Box::new(NativeFunc {
                            name: "__zz_io_stdout_write".to_string(),
                            arity: entry.arity,
                        }));
                        return self
                            .call(nf, vec![Value::Str(final_str.into())], *span)
                            .map(Flow::Value);
                    }

                    let is_println = callee_name.unwrap() == "println";
                    let mut arg_vals: Vec<Value> = Vec::with_capacity(args.len() + named.len());
                    for a in args {
                        arg_vals.push(self.eval(a)?.into_value()?);
                    }
                    for (_, v) in named {
                        arg_vals.push(self.eval(v)?.into_value()?);
                    }
                    let arr = Value::Array(std::sync::Arc::new(arg_vals));
                    let sep = Value::Str(String::from(" ").into());
                    let newline = Value::Bool(is_println);
                    let entry =
                        self.natives
                            .get("__zz_io_print_args")
                            .copied()
                            .ok_or_else(|| {
                                EvalError::new(
                                    "internal native __zz_io_print_args not found",
                                    *span,
                                )
                            })?;
                    let nf = Value::Native(Box::new(NativeFunc {
                        name: "__zz_io_print_args".to_string(),
                        arity: entry.arity,
                    }));
                    return self
                        .call(nf, vec![arr, sep, newline], *span)
                        .map(Flow::Value);
                }

                // Single-argument fast path: `print(v)`/`println(v)` call
                // `__zz_io_print_one`/`__zz_io_println_one` directly,
                // skipping the pure-ZZ body's generic instantiation and the
                // intermediate `Value::Str`.
                let is_one_arg_print_call = callee_name
                    .is_some_and(|cn| matches!(cn, "print" | "println"))
                    && args.len() == 1
                    && named.is_empty()
                    && callee_name.is_some_and(|cn| self.env.get(cn).is_none());
                if is_one_arg_print_call {
                    let is_println = callee_name.unwrap() == "println";
                    let arg_val = self.eval(&args[0])?.into_value()?;
                    let native_name = if is_println {
                        "__zz_io_println_one"
                    } else {
                        "__zz_io_print_one"
                    };
                    let entry = self.natives.get(native_name).copied().ok_or_else(|| {
                        EvalError::new(format!("internal native `{native_name}` not found"), *span)
                    })?;
                    let nf = Value::Native(Box::new(NativeFunc {
                        name: native_name.to_string(),
                        arity: entry.arity,
                    }));
                    return self.call(nf, vec![arg_val], *span).map(Flow::Value);
                }

                let f = self.eval(callee)?.into_value()?;
                let mut arg_vals: Vec<Value> = Vec::with_capacity(args.len() + named.len());
                for a in args {
                    arg_vals.push(self.eval(a)?.into_value()?);
                }
                let mut named_vals: Vec<(String, Value)> = Vec::with_capacity(named.len());
                for (n, v) in named {
                    named_vals.push((n.name.clone(), self.eval(v)?.into_value()?));
                }
                if !named_vals.is_empty() {
                    if let Value::Func(fv) = &f {
                        let n = fv.params.len();
                        let mut reordered: Vec<Option<Value>> = vec![None; n];
                        for (i, v) in arg_vals.iter().enumerate() {
                            if i < n {
                                reordered[i] = Some(v.clone());
                            }
                        }
                        for (name, val) in &named_vals {
                            if let Some(i) = fv.params.iter().position(|p| &p.name.name == name) {
                                reordered[i] = Some(val.clone());
                            }
                        }
                        // Unfilled slots take their default (evaluated in
                        // the caller's environment); slots without defaults
                        // fall back to unit and let `call` report arity.
                        let mut filled: Vec<Value> = Vec::with_capacity(n);
                        for (i, slot) in reordered.into_iter().enumerate() {
                            match slot {
                                Some(v) => filled.push(v),
                                None => match fv.params.get(i).and_then(|p| p.default.as_ref()) {
                                    Some(d) => filled.push(self.eval(d)?.into_value()?),
                                    None => filled.push(Value::Unit),
                                },
                            }
                        }
                        arg_vals = filled;
                    }
                }
                self.call(f, arg_vals, *span).map(Flow::Value)
            }
            Expr::Closure { params, body, .. } => {
                Ok(Flow::Value(Value::Func(std::rc::Rc::new(FuncValue {
                    params: params.clone(),
                    body: (**body).clone(),
                    env: self.env.clone(),
                    chunk: None,
                    chunk_defaults: Vec::new(),
                    // Closure: the body's tail expression is the value.
                    tail_value: true,
                }))))
            }
            Expr::If {
                cond,
                then,
                els,
                span,
                ..
            } => {
                let c = self.eval(cond)?.into_value()?;
                if !matches!(c, Value::Bool(_)) {
                    return Err(EvalError::new("`if` condition must be a bool", *span));
                }
                if c.is_truthy() {
                    self.eval_block(then)
                } else {
                    match els {
                        Some(e) => self.eval(e),
                        None => Ok(Flow::Value(Value::Unit)),
                    }
                }
            }
            Expr::Is { expr, ty, .. } => {
                // `expr is T` → `Bool`: compare the value's dynamic type name
                // with the expected type-name spelling (flow-sensitive
                // narrowing is a checker concern; the VM just evaluates).
                let v = self.eval(expr)?.into_value()?;
                let actual = match &v {
                    Value::Int(_) => "int",
                    Value::Float(_) => "float",
                    Value::Bool(_) => "bool",
                    Value::Str(_) => "str",
                    Value::Unit => "unit",
                    Value::Bytes(_) => "bytes",
                    Value::Array(_) => "array",
                    Value::FlatArray(_) => "array",
                    Value::Dict(_) => "dict",
                    Value::Tuple(_) => "tuple",
                    Value::Range(_) => "range",
                    Value::Func(_) => "func",
                    Value::Db(_) => "db",
                    Value::Json(_) => "json",
                    Value::Result(_) => "result",
                    Value::Option(_) => "option",
                    Value::Chan(_) => "chan",
                    Value::HttpRequest(_) => "http.request",
                    Value::HttpServer(_) => "http.server",
                    Value::TcpStream(_) => "tcp.stream",
                    Value::TcpListener(_) => "tcp.listener",
                    Value::Response(_) => "http.response",
                    Value::Object(o) => o.name.as_str(),
                    Value::Native(_) | Value::Opaque(_) | Value::Weak(_) | Value::TaskJoin(_) => {
                        "value"
                    }
                };
                let expected = match &ty.kind {
                    TyKind::Int => "int",
                    TyKind::Float => "float",
                    TyKind::Bool => "bool",
                    TyKind::Str => "str",
                    TyKind::Unit => "unit",
                    TyKind::Array(_) => "array",
                    TyKind::Dict(_, _) => "dict",
                    TyKind::Option(_) => "option",
                    TyKind::Result(_, _) => "result",
                    TyKind::Func(_, _) => "func",
                    TyKind::Tuple(_) => "tuple",
                    TyKind::Named(name, _) => name.as_str(),
                    TyKind::Union(_) => "value",
                    TyKind::Ptr { .. } => "ptr",
                    TyKind::Void => "void",
                };
                Ok(Flow::Value(Value::Bool(actual == expected)))
            }
            Expr::While {
                cond, body, span, ..
            } => {
                let mut result = Value::Unit;
                loop {
                    let c = self.eval(cond)?.into_value()?;
                    if !matches!(c, Value::Bool(_)) {
                        return Err(EvalError::new("`while` condition must be a bool", *span));
                    }
                    if !c.is_truthy() {
                        break;
                    }
                    match self.eval_block(body)? {
                        Flow::Value(v) => result = v,
                        Flow::Return(v) => return Ok(Flow::Return(v)),
                        Flow::Break(_) => break,
                        Flow::Continue(_) => {}
                        Flow::Yield(_) => return Err(EvalError::yield_escape()),
                    }
                }
                Ok(Flow::Value(result))
            }
            Expr::Match {
                scrutinee,
                arms,
                span,
                ..
            } => {
                let sv = self.eval(scrutinee)?.into_value()?;
                for arm in arms {
                    let mut scope = Env::with_parent(&self.env);
                    if Self::match_pattern(&arm.pat, &sv, &mut scope) {
                        let prev = std::mem::replace(&mut self.env, scope);
                        // Check match guard if present
                        if let Some(ref guard) = arm.guard {
                            let guard_val = self.eval(guard)?.into_value()?;
                            match guard_val {
                                Value::Bool(true) => {}
                                _ => {
                                    self.env = prev;
                                    continue;
                                }
                            }
                        }
                        let result = self.eval(&arm.body);
                        self.env = prev;
                        return result;
                    }
                }
                Err(EvalError::new(
                    "non-exhaustive match: no arm matched",
                    *span,
                ))
            }
            Expr::IfLet {
                pat,
                value,
                then,
                els,
                ..
            } => {
                let v = self.eval(value)?.into_value()?;
                let mut scope = Env::with_parent(&self.env);
                if Self::match_pattern(pat, &v, &mut scope) {
                    let prev = std::mem::replace(&mut self.env, scope);
                    let result = self.eval_block(then);
                    self.env = prev;
                    result
                } else {
                    match els {
                        Some(e) => self.eval(e),
                        None => Ok(Flow::Value(Value::Unit)),
                    }
                }
            }
            Expr::Try { expr, span, .. } => {
                let v = self.eval(expr)?.into_value()?;
                match v {
                    Value::Option(Some(inner)) => Ok(Flow::Value(*inner)),
                    Value::Option(None) => Ok(Flow::Return(Value::Option(None))),
                    Value::Result(r) => match &*r {
                        Ok(inner) => Ok(Flow::Value(inner.clone())),
                        Err(e) => {
                            // V1 error conversion: if the program defines a
                            // single `convert_to_*` for this error source type,
                            // call it; otherwise propagate unchanged (identity).
                            // The checker guarantees at most one conversion per
                            // source type, so single-candidate dispatch is sound.
                            let converted = self.try_convert_err(e.clone(), *span)?;
                            Ok(Flow::Return(Value::Result(Box::new(Err(converted)))))
                        }
                    },

                    other => Err(EvalError::new(
                        format!("cannot use `?` on a value of type `{other}`"),
                        *span,
                    )),
                }
            }
            Expr::Block(b) => self.eval_block(b),
            Expr::Break { span, .. } => Ok(Flow::Break(*span)),
            Expr::Continue { span, .. } => Ok(Flow::Continue(*span)),
            Expr::Array { elems, .. } => {
                let mut vs = Vec::with_capacity(elems.len());
                for e in elems {
                    vs.push(self.eval(e)?.into_value()?);
                }
                Ok(Flow::Value(Value::Array(std::sync::Arc::new(vs))))
            }
            Expr::Tuple { items, .. } => {
                let mut vs = Vec::with_capacity(items.len());
                for e in items {
                    vs.push(self.eval(e)?.into_value()?);
                }
                Ok(Flow::Value(Value::Array(std::sync::Arc::new(vs))))
            }
            Expr::ListComp {
                body,
                var,
                iter,
                filter,
                ..
            } => {
                let it = self.eval(iter)?.into_value()?;
                let mut results = Vec::new();
                match it {
                    Value::Array(items) => {
                        let owned =
                            std::sync::Arc::try_unwrap(items).unwrap_or_else(|a| (*a).clone());
                        for item in owned {
                            let mut scope = Env::with_parent(&self.env);
                            scope.define(&var.name, item);
                            let prev = std::mem::replace(&mut self.env, scope);
                            let dominated = if let Some(f) = filter {
                                let cond = self.eval(f)?.into_value()?;
                                matches!(cond, Value::Bool(true))
                            } else {
                                true
                            };
                            if dominated {
                                let v = self.eval(body)?.into_value()?;
                                results.push(v);
                            }
                            self.env = prev;
                        }
                    }
                    Value::Range(r) => {
                        let (start, end, step) = (r.start, r.end, r.step);
                        let mut i = start;
                        if step > 0 {
                            while i < end {
                                let mut scope = Env::with_parent(&self.env);
                                scope.define(&var.name, Value::Int(i));
                                let prev = std::mem::replace(&mut self.env, scope);
                                let dominated = if let Some(f) = filter {
                                    let cond = self.eval(f)?.into_value()?;
                                    matches!(cond, Value::Bool(true))
                                } else {
                                    true
                                };
                                if dominated {
                                    let v = self.eval(body)?.into_value()?;
                                    results.push(v);
                                }
                                self.env = prev;
                                i += step;
                            }
                        } else if step < 0 {
                            while i > end {
                                let mut scope = Env::with_parent(&self.env);
                                scope.define(&var.name, Value::Int(i));
                                let prev = std::mem::replace(&mut self.env, scope);
                                let dominated = if let Some(f) = filter {
                                    let cond = self.eval(f)?.into_value()?;
                                    matches!(cond, Value::Bool(true))
                                } else {
                                    true
                                };
                                if dominated {
                                    let v = self.eval(body)?.into_value()?;
                                    results.push(v);
                                }
                                self.env = prev;
                                i += step;
                            }
                        }
                    }
                    other => {
                        return Err(EvalError::new(
                            format!("cannot iterate a value of type `{other}`"),
                            iter.span(),
                        ));
                    }
                }
                Ok(Flow::Value(Value::Array(std::sync::Arc::new(results))))
            }
            Expr::Dict { entries, .. } => {
                let mut pairs = Vec::with_capacity(entries.len());
                for (k, v) in entries {
                    let kv = self.eval(k)?.into_value()?;
                    let vv = self.eval(v)?.into_value()?;
                    pairs.push((kv, vv));
                }
                Ok(Flow::Value(Value::Dict(std::sync::Arc::new(
                    crate::value::DictData::from_entries(pairs),
                ))))
            }
            Expr::Variant {
                name, arg, span, ..
            } => {
                let av = match arg {
                    Some(a) => Some(self.eval(a)?.into_value()?),
                    None => None,
                };
                match (name.as_str(), av) {
                    ("ok", Some(v)) => Ok(Flow::Value(Value::Result(Box::new(Ok(v))))),
                    ("ok", None) => Err(EvalError::new("`.ok` requires an argument", *span)),
                    ("err", Some(v)) => Ok(Flow::Value(Value::Result(Box::new(Err(v))))),
                    ("err", None) => Err(EvalError::new("`.err` requires an argument", *span)),
                    ("some", Some(v)) => Ok(Flow::Value(Value::Option(Some(Box::new(v))))),
                    ("some", None) => Err(EvalError::new("`.some` requires an argument", *span)),
                    ("none", None) => Ok(Flow::Value(Value::Option(None))),
                    ("none", Some(_)) => Err(EvalError::new("`.none` takes no argument", *span)),
                    (other, _) => Err(EvalError::new(
                        format!("unknown variant constructor `.{other}`"),
                        *span,
                    )),
                }
            }
            Expr::Field {
                obj, name, span, ..
            } => {
                let v = self.eval(obj)?.into_value()?;
                object_field(&v, name, *span).map(Flow::Value)
            }
            Expr::Range {
                start, end, span, ..
            } => {
                let s = self.eval(start)?.into_value()?;
                let e = self.eval(end)?.into_value()?;
                match (s, e) {
                    (Value::Int(a), Value::Int(b)) => {
                        Ok(Flow::Value(Value::Range(Box::new(RangeValue {
                            start: a,
                            end: b,
                            step: 1,
                        }))))
                    }
                    _ => Err(EvalError::new("range bounds must be integers", *span)),
                }
            }
            Expr::StructInit {
                name, fields, span, ..
            } => {
                let obj = self.build_struct_value(name, fields, *span, 0)?;
                Ok(Flow::Value(Value::Object(std::sync::Arc::new(obj))))
            }
            Expr::Index {
                obj, index, span, ..
            } => {
                // Move fusion (#242): indexed field reads take the
                // container, clone one element, and restore — O(1)
                // instead of cloning the field array. Falls back for
                // anything outside the fused shape.
                if let Some(v) = self.try_move_index_read(obj, index, *span)? {
                    return Ok(Flow::Value(v));
                }
                let ov = self.eval(obj)?.into_value()?;
                let iv = self.eval(index)?.into_value()?;
                get_index(&ov, &iv, *span).map(Flow::Value)
            }
            Expr::Slice {
                obj,
                start,
                end,
                span,
                ..
            } => {
                let ov = self.eval(obj)?.into_value()?;
                let s = match start {
                    Some(e) => match self.eval(e)?.into_value()? {
                        Value::Int(i) => Some(i),
                        other => {
                            return Err(EvalError::new(
                                format!("slice bound must be `int`, found `{other}`"),
                                e.span(),
                            ))
                        }
                    },
                    None => None,
                };
                let e = match end {
                    Some(e) => match self.eval(e)?.into_value()? {
                        Value::Int(i) => Some(i),
                        other => {
                            return Err(EvalError::new(
                                format!("slice bound must be `int`, found `{other}`"),
                                e.span(),
                            ))
                        }
                    },
                    None => None,
                };
                slice_value(&ov, s, e, *span).map(Flow::Value)
            }
        }
    }

    pub(crate) fn eval_block(&mut self, block: &Block) -> Result<Flow, EvalError> {
        let scope = Env::with_parent(&self.env);
        let prev = std::mem::replace(&mut self.env, scope);
        let mut result = Flow::Value(Value::Unit);
        for stmt in &block.stmts {
            result = self.run_stmt(stmt)?;
            if matches!(result, Flow::Return(_) | Flow::Break(_) | Flow::Continue(_)) {
                break;
            }
        }
        self.env = prev;
        Ok(result)
    }

    pub(crate) fn match_pattern(pat: &Pattern, value: &Value, scope: &mut EnvLink) -> bool {
        match pat {
            Pattern::Wildcard { .. } => true,
            Pattern::Binding { name, .. } => {
                scope.define(&name.name, value.clone());
                true
            }
            Pattern::Literal { value: lit, .. } => value_matches_lit(value, lit),
            Pattern::Variant { name, arg, .. } => {
                // Tag-first matching: a bare pattern (no payload) is a
                // tag-only test (parity with the AOT backend, which checks
                // `tag == ZZ_RESULT_OK/ERR`). The checker rejects bare
                // `.ok`/`.err`/`.some` on typed code, but the runtime must
                // still answer sanely — never the *opposite* variant. The
                // old `(None, None) => true` encoding conflated "wrong
                // variant" with "right variant, no payload" and matched
                // inverted (bare `.ok` hit `Err`, bare `.err` hit `Ok`).
                match (name.as_str(), value) {
                    ("some", Value::Option(opt)) => match (arg.as_deref(), opt.as_deref()) {
                        (Some(p), Some(v)) => Self::match_pattern(p, v, scope),
                        (None, Some(_)) => true,
                        _ => false,
                    },
                    ("none", Value::Option(opt)) => arg.is_none() && opt.is_none(),
                    #[allow(clippy::manual_ok_err)]
                    ("ok", Value::Result(r)) => match (&**r, arg.as_deref()) {
                        (Ok(v), Some(p)) => Self::match_pattern(p, v, scope),
                        (Ok(_), None) => true,
                        _ => false,
                    },
                    #[allow(clippy::manual_ok_err)]
                    ("err", Value::Result(r)) => match (&**r, arg.as_deref()) {
                        (Err(e), Some(p)) => Self::match_pattern(p, e, scope),
                        (Err(_), None) => true,
                        _ => false,
                    },
                    // User enums erase to qualified `Object`s
                    // (`Token.IntLit`): the pattern names the variant
                    // short (`.IntLit(v)`), so match on the trailing
                    // segment. Cross-enum confusion is impossible —
                    // the checker guarantees the scrutinee's type.
                    (vname, Value::Object(obj))
                        if obj.name.rsplit('.').next().unwrap_or("") == vname =>
                    {
                        let field_values: Vec<&Value> = obj.fields.iter().map(|(_, v)| v).collect();
                        match arg.as_deref() {
                            // Bare pattern `.Op` — unit match, no payload.
                            None => field_values.is_empty(),
                            // Single field (backward compat: field "value").
                            Some(p) if field_values.len() == 1 => {
                                Self::match_pattern(p, field_values[0], scope)
                            }
                            // Multi-field tuple pattern `.Op(k, p)` —
                            // positional match against value0, value1, ...
                            Some(Pattern::Tuple { pats, .. })
                                if pats.len() == field_values.len() =>
                            {
                                pats.iter()
                                    .zip(field_values.iter())
                                    .all(|(pat, val)| Self::match_pattern(pat, val, scope))
                            }
                            _ => false,
                        }
                    }
                    _ => false,
                }
            }
            Pattern::Tuple { pats, .. } => {
                if let Value::Array(items) = value {
                    if pats.len() != items.len() {
                        return false;
                    }
                    for (pat, item) in pats.iter().zip(items.iter()) {
                        if !Self::match_pattern(pat, item, scope) {
                            return false;
                        }
                    }
                    true
                } else {
                    false
                }
            }
            Pattern::Or { pats, .. } => {
                for p in pats {
                    // Try each alternative in a throwaway child scope so
                    // failed alternatives leave no bindings behind.
                    let mut trial = Env::with_parent(scope);
                    if Self::match_pattern(p, value, &mut trial) {
                        scope.absorb_locals(&trial);
                        return true;
                    }
                }
                false
            }
        }
    }

    pub fn call(&mut self, f: Value, mut args: Vec<Value>, span: Span) -> Result<Value, EvalError> {
        match f {
            Value::Native(nf) => {
                // sqlz/pg/my query/exec (+ aliases) are variadic over bound
                // params (template + N params [+ struct marker]); skip the
                // fixed arity gate for them.
                let is_db = matches!(
                    nf.name.as_str(),
                    "sqlz.query"
                        | "std.sqlz.query"
                        | "sqlz.exec"
                        | "std.sqlz.exec"
                        | "pg.query"
                        | "pg.exec"
                        | "postgres.query"
                        | "postgres.exec"
                        | "std.sqlz.postgres.query"
                        | "std.sqlz.postgres.exec"
                        | "my.query"
                        | "my.exec"
                        | "mysql.query"
                        | "mysql.exec"
                        | "std.sqlz.mysql.query"
                        | "std.sqlz.mysql.exec"
                );
                if !is_db
                    && !crate::runtime::is_variadic_native(&nf.name)
                    && args.len() != nf.arity
                    && !fill_default_headers(&nf.name, &mut args, nf.arity)
                {
                    return Err(EvalError::new(
                        format!("expected {} arguments, found {}", nf.arity, args.len()),
                        span,
                    ));
                }
                match self.natives.get(&nf.name) {
                    Some(entry) => (entry.f)(self, &mut args, span),
                    // C-only plugins resolve by name from the global registry.
                    None => match crate::c_abi::call(&nf.name, &mut args, span) {
                        Some(result) => result,
                        None => Err(EvalError::new(
                            format!("unknown native function `{}`", nf.name),
                            span,
                        )),
                    },
                }
            }
            Value::Func(fv) => self.call_func(fv, args, span),
            other => Err(EvalError::new(
                format!("cannot call a value of type `{other}`"),
                span,
            )),
        }
    }

    fn call_func(
        &mut self,
        fv: std::rc::Rc<FuncValue>,
        mut args: Vec<Value>,
        span: Span,
    ) -> Result<Value, EvalError> {
        if args.len() > fv.params.len() {
            return Err(EvalError::new(
                format!(
                    "expected {} arguments, found {}",
                    fv.params.len(),
                    args.len()
                ),
                span,
            ));
        }
        if args.len() < fv.params.len() {
            // Fill omitted trailing defaults (evaluated in the caller's
            // environment, mirroring call-site inline expansion). Every
            // missing slot must have a default; the first default-less
            // slot is still an arity error, matching the checker.
            for p in &fv.params[args.len()..] {
                match &p.default {
                    Some(d) => {
                        let v = self.eval(d)?.into_value()?;
                        args.push(v);
                    }
                    None => {
                        return Err(EvalError::new(
                            format!(
                                "expected {} arguments, found {}",
                                fv.params.len(),
                                args.len()
                            ),
                            span,
                        ));
                    }
                }
            }
        }
        let mut scope = Env::with_parent(&fv.env);
        for (p, v) in fv.params.iter().zip(args) {
            scope.define(&p.name.name, v);
        }
        let prev = std::mem::replace(&mut self.env, scope);
        let result = match &fv.chunk {
            Some(chunk) => {
                let mut vm = crate::vm::Vm::new();
                for p in &fv.params {
                    vm.push(self.env.get(&p.name.name).unwrap().clone());
                }
                vm.run_chunk_with_base(chunk, self, 0)
            }
            None => {
                // Green-thread tasks cannot run interpreted code: yields
                // cannot unwind Rust call-stack frames. Compiled callers
                // never reach here (every function has a chunk); anything
                // else is a loud error, not a silent hang or corruption.
                if self.task_mode {
                    return Err(EvalError::new(
                        "spawned task cannot call an interpreted function (no compiled chunk)",
                        span,
                    ));
                }
                // Track interpreter depth so blocking natives on executor
                // threads park instead of yielding across these frames.
                crate::value::with_interp_depth(|| {
                    self.defer_stacks.push(Vec::new());
                    let r = self.eval(&fv.body);
                    let defers = self.defer_stacks.pop().unwrap();
                    for closure in defers.into_iter().rev() {
                        let _ = self.call(closure, vec![], span)?;
                    }
                    r
                })
            }
        };
        self.env = prev;
        match result? {
            // Only closures yield their body's tail expression. A named
            // function's fall-through is `unit`; values come from `return`.
            Flow::Value(v) if fv.tail_value => Ok(v),
            Flow::Value(_) => Ok(Value::Unit),
            Flow::Return(v) => Ok(v),
            Flow::Break(span) => Err(EvalError::new("`break` outside of a loop", span)),
            Flow::Continue(span) => Err(EvalError::new("`continue` outside of a loop", span)),
            Flow::Yield(_) => Err(EvalError::yield_escape()),
        }
    }
}
