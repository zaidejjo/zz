//! Codegen state, buffer management, and variable lookup scopes.
//!
//! Holds the [`NameCtx`] scope-aware C identifier allocator and the
//! [`Lowerer`] codegen state (reachability sets, typed program, escape
//! analysis, arena/defer/closure buffers). Also contains the scalar
//! classification helpers shared by the expression and statement
//! lowerers.

use super::expr::{intern_tag, is_stdlib_cname};
use std::collections::HashMap;
use std::collections::HashSet;

use zz_frontend::ast::{Expr, ImportItem, Pattern, Stmt};

use zz_codegen_types::{demangle, mangle};

/// Max params for cross-function inlining at the codegen level.
pub(crate) const MAX_INLINE_PARAMS: usize = 8;

/// Extract the creation counter from a C identifier for scope tracking.
/// Plain locals are `vN`; owner-cell derefs are `(*_cellN)`; green frame
/// cells are `(*_gcellN)` (same counter discipline — the `_gcellN`
/// pointers are function-scope, restored from the frame on resume).
/// Anything else (temps like `__tail1`, global ids) returns `usize::MAX`
/// so `pop_scope` drops it with the current scope.
fn cid_counter(cid: &str) -> usize {
    if let Some(rest) = cid.strip_prefix('v') {
        if let Ok(n) = rest.parse::<usize>() {
            return n;
        }
    }
    if let Some(rest) = cid.strip_prefix("(*_cell") {
        if let Some(num) = rest.strip_suffix(')') {
            if let Ok(n) = num.parse::<usize>() {
                return n;
            }
        }
    }
    if let Some(rest) = cid.strip_prefix("(*_gcell") {
        if let Some(num) = rest.strip_suffix(')') {
            if let Ok(n) = num.parse::<usize>() {
                return n;
            }
        }
    }
    usize::MAX
}

/// A straight-line binding of a ZZ name to a pure-scalar array literal:
/// the source element expressions plus their eagerly-resolved raw C
/// scalar texts and C types. Lets `arr[i]` with a literal in-bounds
/// index forward directly to the element's raw C expression (SROA):
/// `arr := [i, i + 1, i + 2]; a = a + arr[0] + arr[2]` lowers to
/// `(int64_t)((v18 + v20) + (v20 + 2))` with no `zz_index_get` call,
/// matching what Rust does for stack arrays.
///
/// Soundness: entries die on any reassignment of the name, on any
/// reassignment of a name mentioned by an element, on any call taking
/// the name (possible mutation/retention), on closure capture of the
/// name, and at every scope pop — so a forwarded text always denotes
/// the live value of the same iteration and scope.
#[derive(Clone)]
pub(crate) struct StackArrayEntry {
    /// Source element expressions (for mention-based invalidation).
    pub(crate) elems: Vec<Expr>,
    /// Eagerly-resolved `(raw C text, C scalar type)` per element,
    /// resolved at record time so later scope changes cannot skew them.
    pub(crate) raw: Vec<(String, &'static str)>,
    /// The binding's C local at record time (for release elision).
    pub(crate) declared_cvar: String,
    /// True when the RHS took the stack-promotion path (header + items
    /// on the C stack, scalar elements ⇒ nothing to release). Lets
    /// `loop_scope_end` skip the `zz_release`, which is both a no-op
    /// and a codegen barrier pinning the dead construction.
    pub(crate) promoted: bool,
}

/// A compile-time constant value. Only literals (and const-propagated
/// scalar bindings) reach here — handles, functions, and natives never do.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ConstValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

/// A compile-time constant scalar value tracked for constant propagation.
///
/// Only `int64_t`/`double`/`bool` literals are propagated through variables
/// (Phase 3c). String folding stays literal-only (3a) since tracking string
/// bindings across calls/escapes is unsound without alias analysis.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ConstVal {
    pub value: ConstValue,
}
/// Scope-aware C identifier allocator (handles shadowing).
#[derive(Default, Clone)]
pub struct NameCtx {
    /// zz var name → stack of active (C identifier, C type) tuples (innermost last).
    pub(crate) stack: HashMap<String, Vec<(String, String)>>,
    pub(crate) counter: usize,
    /// Module-level globals: zz name → (C global id, C type).
    /// Checked after the local stack, so locals shadow globals.
    /// Never cleared by push/pop_scope.
    pub(crate) globals: HashMap<String, (String, String)>,
    /// Owner-cell pointers for closure-captured locals: zz name → stack of
    /// (creation counter, pointer expr, deref expr). The stack entry pushed
    /// alongside holds the deref expr as its C id, so ordinary reads/writes
    /// go through the shared cell with no special-casing at use sites.
    pub(crate) cell_ptrs: HashMap<String, Vec<(usize, String, String)>>,
    /// Closure environment captures: zz name → (deref expr, C type).
    /// Checked after the local stack (locals shadow captures), before globals.
    /// Never cleared by push/pop_scope: the env outlives inner scopes.
    pub(crate) cap_deref: HashMap<String, (String, String)>,
    /// Closure environment cell pointers: zz name → pointer expr (`env[i]`).
    /// Used when a nested closure captures an outer capture (shared cell).
    pub(crate) cap_ptrs: HashMap<String, String>,
    /// Names in the current body captured by a nested closure literal.
    /// Bindings for these names are heap-cell-allocated so the closure
    /// environment shares them (match VM by-reference capture semantics).
    /// Set once per function/closure body; never modified by push/pop.
    pub(crate) capture_set: HashSet<String>,
    /// Locals in the current body that are safe to lower as flat (unboxed)
    /// arrays: declared as `name: [scalar|unboxed-struct] = []` and used
    /// only through the operations the flat layout implements (`push`,
    /// integer index reads, `len`, `for x in arr`). Computed once per
    /// function/closure body by `flat_array_locals`; a name that escapes
    /// (call argument, return, capture, rebinding, slice, any other method)
    /// is absent and keeps the boxed `zz_value` layout.
    pub(crate) flat_locals: HashSet<String>,
    /// Inferred flat scalar array element types for `ty: None` declarations.
    pub(crate) flat_scalar_types: HashMap<String, String>,
    /// Inferred flat *row* arrays: `a := []` whose every push appends a flat
    /// scalar array. These lower to `zz_flat_row *` (see
    /// `param_escape::untyped_flat_rows_uses_ok`).
    pub(crate) flat_rows: HashSet<String>,
    /// Outer flat-row name -> inner row element C type (`int64_t`, `double`,
    /// `bool`). Read by the nested index lowering.
    pub(crate) flat_row_inner: HashMap<String, String>,
    /// Stack of counter snapshots for scope tracking. `push_scope` records
    /// the current counter; `pop_scope` removes all entries whose C id was
    /// created at or after that counter value.
    pub(crate) scope_markers: Vec<usize>,
    /// zz var name → statically-known length of the array literal it was
    /// most recently bound to (straight-line code only). Used to fold
    /// `len(v)` to a constant so tight loops lower to raw scalar arith.
    pub(crate) array_lens: HashMap<String, usize>,
    /// zz var name → dict literal entry count, for folding `len(dict_var)`
    /// to a constant. Mirrors `array_lens`.
    pub(crate) dict_lens: HashMap<String, usize>,
    /// zz var name → C expression for its runtime length (e.g. from
    /// `[val; N]` where N is a variable). Used by bounds-check elimination:
    /// when a loop var `i` is bounded by `limit` and `arr.len_expr == limit`,
    /// `arr[i]` is provably in bounds and the `zz_flat_index` check elides.
    pub(crate) array_len_exprs: HashMap<String, String>,
    /// Loop variable name → upper bound C expression (from `for i in 0..limit`).
    /// Used by bounds-check elimination: when `arr.len_expr == limit`, `arr[i]`
    /// inside the loop is provably in bounds.
    pub(crate) loop_bounds: HashMap<String, String>,
    /// Stack parallel to `scope_markers` recording which `loop_bounds` keys
    /// each scope introduced, so `pop_scope` removes exactly those (outer
    /// loop bounds survive nested-loop scopes). See `set_loop_bound`.
    pub(crate) loop_bounds_scopes: Vec<Vec<String>>,
    /// C identifiers whose current value is statically known to be
    /// non-negative: loop counters from `for i in <non-negative start>`, plus
    /// locals whose last assignment was a literal or a sum/product of
    /// non-negative values. Flat index lowering emits `zz_flat_index_nn`
    /// (single unsigned range check) for these instead of the general
    /// `zz_flat_index` (which must also fold negative indices). Sound because
    /// every plain reassignment re-evaluates the flag and any other form
    /// clears it; keyed by C id, the set is per function body and dies with
    /// the binding's scope.
    pub(crate) nonneg: HashSet<String>,
    /// zz var name → pure-scalar array literal elements it was most
    /// recently bound to (straight-line code only). Used to forward
    /// `arr[lit]` reads to the element's raw C expression, eliminating
    /// the per-iteration `zz_index_get` call plus boxing. See
    /// [`StackArrayEntry`] for the invalidation contract.
    pub(crate) stack_array_elems: HashMap<String, StackArrayEntry>,
    /// C var most recently emitted by the stack-promotion path (`_vN`),
    /// if any. Consumed by the very next array-binding record (which
    /// checks it against the emitted RHS); stale values are harmless
    /// because the equality check fails and promotion reads false.
    /// Cleared with scopes (see `pop_scope`).
    pub(crate) last_promoted_array: Option<String>,
    /// zz var name → checker type from the type system. Used by method
    /// dispatch to select the correct namespace (e.g., `"str"` for strings
    /// vs `"vec"` for arrays) when multiple natives share a method name.
    pub(crate) checker_types: HashMap<String, zz_checker::Type>,
    /// Enclosing top-level item whose body is being lowered (function name,
    /// `Type.method`, or `<top>`): scopes typed-AST lookups so same-span
    /// nodes in different functions never share types.
    pub(crate) current_scope: String,
    /// User-function name → (C return type, arity) for scalar-specialized
    /// functions (`zz_fn_f_u` variants taking/returning raw C scalars).
    /// Seeded from `Lowerer::specialized` into every fresh `NameCtx` so the
    /// free `scalar_operand_type` classifier recognizes specialized calls
    /// (and their nested arithmetic) without a signature change. Never
    /// cleared by push/pop_scope: it is program-global.
    /// zz var name → (C return type, arity, is_generic, scalar_mask) for
    /// scalar-specialized functions (`zz_fn_f_u` variants taking/returning
    /// raw C scalars). `scalar_mask[i]` is true when param `i` is scalar
    /// (raw C type), false when refcounted (`zz_value*`). `is_generic` is
    /// true for monomorphized generic calls (which need the `_T_<types>`
    /// C suffix) and false for plain scalar functions (which use the plain
    /// `zz_fn_<name>` C symbol).
    pub(crate) scalar_fn_sigs: HashMap<String, (&'static str, usize, bool, Vec<bool>)>,
    /// Maps flat struct loop var names to (array C id, index var name) for
    /// SROA: `p.x` in `for p in pts { sum += p.x }` rewrites to
    /// `({pts})[_idx].x` directly, eliminating the per-iteration struct copy.
    pub(crate) flat_struct_loop_vars: HashMap<String, (String, String, String)>,
    /// zz_value variable name → (flat buffer C expression, element ctype).
    /// Populated when a list comprehension `[scalar for _ in 0..n]` produces
    /// flat storage instead of a boxed array. Enables direct `buf[i]` reads
    /// and writes through `flat_index_receiver` / index stores.
    pub(crate) flat_backing: HashMap<String, (String, String)>,
    /// Last list comprehension that produced flat storage: (flat buffer C id,
    /// element ctype). Set by ListComp lowering, consumed by Decl handler to
    /// declare the target variable as a flat local instead of zz_value.
    pub(crate) last_flat_comp: Option<(String, String)>,
    /// Fresh dict locals: `d := {}` declarations whose only uses are
    /// `d[k] = v` inserts and `len(d)` reads in the current scope.
    /// Computed once per function/closure body by
    /// [`crate::param_escape::fresh_dict_locals`]. These lower to a
    /// pre-sized arena dict with direct `entries[]` writes instead of
    /// `zz_index_set`. Populated in `emit_func_block`; cleared by
    /// `push_scope`/`pop_scope` like other per-body state.
    pub(crate) fresh_dict_locals: HashSet<String>,
    /// True while lowering inside a monomorphized `_u` function body. Args
    /// are already raw C scalars there — box_scalar_operand must not re-box
    /// them (would produce `zz_int(1)` where `int64_t` is expected).
    pub(crate) in_monomorphized_body: bool,
    /// zz var name → compile-time constant scalar value (straight-line
    /// code only). Used for constant propagation: `x := 5; y := x + 1`
    /// folds to `y := 6` when `x` is provably still 5.
    pub(crate) const_vals: HashMap<String, ConstVal>,
    /// ConstVal keys introduced per scope so `pop_scope` retires them
    /// with the scope (mirrors `loop_bounds_scopes`).
    pub(crate) const_val_scopes: Vec<Vec<String>>,
    /// zz var name → loop nesting depth at which the binding was declared.
    /// Mirrors the escape analysis' scope stack so lowering can tell a
    /// loop-local binding (dies with the iteration) from an outer one
    /// (must not land in a resettable arena) without re-consulting spans.
    pub(crate) binding_loop_depth: HashMap<String, usize>,
    /// Loop nesting depth in force when each scope was pushed, parallel to
    /// `scope_markers`. Restored by `pop_scope` so nested scopes don't leak
    /// depth into outer scopes.
    pub(crate) scope_loop_depths: Vec<usize>,
    /// Current loop nesting depth while lowering a body (0 = no loop).
    /// Updated by the loop lowering around `for`/`while` bodies.
    pub(crate) current_loop_depth: usize,
}

impl NameCtx {
    pub(crate) fn new() -> Self {
        NameCtx {
            stack: HashMap::new(),
            counter: 0,
            globals: HashMap::new(),
            cell_ptrs: HashMap::new(),
            cap_deref: HashMap::new(),
            cap_ptrs: HashMap::new(),
            capture_set: HashSet::new(),
            flat_locals: HashSet::new(),
            flat_scalar_types: HashMap::new(),
            flat_rows: HashSet::new(),
            flat_row_inner: HashMap::new(),
            scope_markers: Vec::new(),
            array_lens: HashMap::new(),
            dict_lens: HashMap::new(),
            array_len_exprs: HashMap::new(),
            loop_bounds: HashMap::new(),
            loop_bounds_scopes: Vec::new(),
            nonneg: HashSet::new(),
            stack_array_elems: HashMap::new(),
            last_promoted_array: None,
            checker_types: HashMap::new(),
            current_scope: zz_checker::TOP_SCOPE.to_string(),
            scalar_fn_sigs: HashMap::new(),
            flat_struct_loop_vars: HashMap::new(),
            flat_backing: HashMap::new(),
            last_flat_comp: None,
            fresh_dict_locals: HashSet::new(),
            in_monomorphized_body: false,
            const_vals: HashMap::new(),
            const_val_scopes: Vec::new(),
            binding_loop_depth: HashMap::new(),
            scope_loop_depths: Vec::new(),
            current_loop_depth: 0,
        }
    }

    /// Generate a fresh C identifier without entering a scope.
    /// Used for temporaries that need a unique name but aren't bound to a zz variable.
    pub(crate) fn fresh(&mut self, prefix: &str) -> String {
        let cid = format!("{prefix}{}", self.counter);
        self.counter += 1;
        cid
    }

    /// Enter a new scope for `name`, returning the fresh C identifier.
    pub(crate) fn enter(&mut self, name: &str) -> String {
        let cid = format!("v{}", self.counter);
        self.counter += 1;
        self.stack
            .entry(name.to_string())
            .or_default()
            .push((cid.clone(), "zz_value".to_string()));
        self.declare_depth(name);
        cid
    }

    /// Enter a new scope for `name` with a specific C type.
    pub(crate) fn enter_with_type(&mut self, name: &str, ctype: &str) -> String {
        let cid = format!("v{}", self.counter);
        self.counter += 1;
        self.stack
            .entry(name.to_string())
            .or_default()
            .push((cid.clone(), ctype.to_string()));
        self.declare_depth(name);
        cid
    }

    /// Record that `name` was declared at the current loop depth, so later
    /// lowering can tell a loop-local binding from an outer one.
    pub(crate) fn declare_depth(&mut self, name: &str) {
        self.binding_loop_depth
            .insert(name.to_string(), self.current_loop_depth);
    }

    /// Loop depth at which `name` was declared, or None if `name` is not
    /// currently in scope (stale entries from closed scopes are ignored).
    ///
    /// Consumed by stack-promotion decisions (stack dicts/objects) to tell a
    /// loop-local binding from an outer one without re-consulting spans.
    #[allow(dead_code)]
    pub(crate) fn binding_loop_depth(&self, name: &str) -> Option<usize> {
        self.stack
            .get(name)
            .and_then(|vec| (!vec.is_empty()).then_some(()))?;
        self.binding_loop_depth.get(name).copied()
    }

    /// Register a module-level global. Locals (stack) always shadow globals.
    pub(crate) fn insert_global(
        &mut self,
        name: &str,
        cid: &str,
        ctype: &str,
        checker_ty: Option<zz_checker::Type>,
    ) {
        self.globals
            .insert(name.to_string(), (cid.to_string(), ctype.to_string()));
        if let Some(ct) = checker_ty {
            self.checker_types.insert(name.to_string(), ct);
        }
    }

    /// Look up the variable's C identifier: locals, then closure captures,
    /// then module globals. Cell locals hold their deref expr (`(*_cellN)`)
    /// as the C id so reads/writes transparently go through shared cells.
    pub(crate) fn lookup(&self, name: &str) -> Option<&str> {
        if let Some((ident, _)) = self.stack.get(name).and_then(|vec| vec.last()) {
            return Some(ident.as_str());
        }
        if let Some((deref, _)) = self.cap_deref.get(name) {
            return Some(deref.as_str());
        }
        self.globals.get(name).map(|(ident, _)| ident.as_str())
    }

    /// [`lookup`] as an owned `String`, falling back to the source name when
    /// the binding is not tracked (e.g. a synthetic `arr_len` on a path that
    /// never registered it). Used by flat-array len/cap references, whose
    /// declared C ids may be either fresh (`vN`) or global (`zz_global_*`).
    pub(crate) fn lookup_or_name(&self, name: &str) -> String {
        self.lookup(name)
            .map(str::to_string)
            .unwrap_or_else(|| name.to_string())
    }

    /// True when `name` resolves to its module-level global right now (no
    /// shadowing local/capture). Used to pick global-safe allocation
    /// strategies (e.g. `realloc` growth for flat global arrays).
    pub(crate) fn resolves_to_global(&self, name: &str) -> bool {
        match (self.lookup(name), self.globals.get(name)) {
            (Some(id), Some((gid, _))) => id == gid,
            _ => false,
        }
    }

    /// Look up the variable's C type (same fallback chain as [`lookup`]).
    pub(crate) fn lookup_type(&self, name: &str) -> Option<&str> {
        if let Some((_, typ)) = self.stack.get(name).and_then(|vec| vec.last()) {
            return Some(typ.as_str());
        }
        if let Some((_, typ)) = self.cap_deref.get(name) {
            return Some(typ.as_str());
        }
        self.globals.get(name).map(|(_, typ)| typ.as_str())
    }

    /// True when `name` has a binding in the current lexical scope: a stack
    /// entry created at or after the innermost `push_scope` marker (or at
    /// function scope when no marker is open). Used to distinguish `:=`
    /// shadowing (an outer binding) from same-scope redeclaration
    /// (assignment), so `if { parts := ... }` shadows an outer `parts`
    /// instead of reassigning it.
    pub(crate) fn is_in_current_scope(&self, name: &str) -> bool {
        let marker = self.scope_markers.last().copied().unwrap_or(0);
        self.stack
            .get(name)
            .and_then(|vec| vec.last())
            .is_some_and(|(cid, _)| cid_counter(cid) >= marker)
    }

    /// Deref expr for an owner cell pointer of C type `ctype`.
    pub(crate) fn owner_deref(ptr: &str) -> String {
        format!("(*{ptr})")
    }

    /// Deref expr for a closure-env slot of C type `ctype`.
    pub(crate) fn cap_deref_of(ptr: &str, ctype: &str) -> String {
        format!("(*({ctype}*){ptr})")
    }

    /// Register an owner cell for a captured local: pushes a stack entry
    /// holding the deref expr (transparent at use sites) and records the
    /// pointer for environment building. `ctr` must be the current
    /// [`counter`](Self::counter) so `pop_scope` retires it with its scope.
    pub(crate) fn enter_cell(
        &mut self,
        name: &str,
        ptr: &str,
        deref: &str,
        ctype: &str,
        ctr: usize,
    ) {
        self.stack
            .entry(name.to_string())
            .or_default()
            .push((deref.to_string(), ctype.to_string()));
        self.cell_ptrs.entry(name.to_string()).or_default().push((
            ctr,
            ptr.to_string(),
            deref.to_string(),
        ));
    }

    /// Enter a pre-minted C identifier for `name` (no counter bump).
    /// Used for guard-hoisted payload bindings, whose declaration text
    /// is emitted before the arm chain (so every arm condition sees it)
    /// while registration happens per-arm, just before its guard.
    pub(crate) fn bind_existing(&mut self, name: &str, cid: String, ctype: &str) {
        self.stack
            .entry(name.to_string())
            .or_default()
            .push((cid, ctype.to_string()));
    }

    /// Pop one owner-cell record for `name` (mirrors a manual [`leave`](Self::leave)).
    pub(crate) fn pop_cell(&mut self, name: &str) {
        if let Some(vec) = self.cell_ptrs.get_mut(name) {
            vec.pop();
            if vec.is_empty() {
                self.cell_ptrs.remove(name);
            }
        }
    }

    /// Whether the active binding for `name` is an owner cell (i.e. the
    /// stack top holds the cell's deref, not a shadowing plain local).
    pub(crate) fn is_owner_cell(&self, name: &str) -> bool {
        let top_deref = self
            .stack
            .get(name)
            .and_then(|v| v.last())
            .map(|(cid, _)| cid.as_str());
        let cell_deref = self
            .cell_ptrs
            .get(name)
            .and_then(|v| v.last())
            .map(|(_, _, d)| d.as_str());
        matches!((top_deref, cell_deref), (Some(a), Some(b)) if a == b)
    }

    /// Shared-cell pointer expr for `name`: the owner cell when active,
    /// else an outer closure capture. Used to build nested environments.
    /// Returns `None` for plain locals, globals, and unknowns.
    pub(crate) fn cell_ptr(&self, name: &str) -> Option<String> {
        if self.is_owner_cell(name) {
            return self
                .cell_ptrs
                .get(name)
                .and_then(|v| v.last())
                .map(|(_, p, _)| p.clone());
        }
        // A shadowing plain local wins over an outer capture.
        if self.stack.get(name).and_then(|v| v.last()).is_some() {
            return None;
        }
        self.cap_ptrs.get(name).cloned()
    }

    /// Register a closure-environment capture: value reads use `deref`
    /// (transparent via [`lookup`](Self::lookup)); `ptr` is shared into
    /// nested environments.
    pub(crate) fn insert_capture(
        &mut self,
        name: &str,
        ptr: &str,
        deref: &str,
        ctype: &str,
        checker_ty: Option<zz_checker::Type>,
    ) {
        self.cap_deref
            .insert(name.to_string(), (deref.to_string(), ctype.to_string()));
        self.cap_ptrs.insert(name.to_string(), ptr.to_string());
        if let Some(ct) = checker_ty {
            self.checker_types.insert(name.to_string(), ct);
        }
    }

    /// Advance and return the next fresh counter value. Used by helpers
    /// that emit a family of related identifiers (e.g., stack-promoted
    /// arrays use three identifiers sharing one counter value).
    pub(crate) fn bump_counter(&mut self) -> usize {
        let c = self.counter;
        self.counter += 1;
        c
    }

    /// Leave the current scope for `name`.
    pub(crate) fn leave(&mut self, name: &str) {
        if let Some(vec) = self.stack.get_mut(name) {
            vec.pop();
        }
    }

    /// Push a scope marker. All entries created after this call (via
    /// `enter`/`enter_with_type`/`fresh`/`enter_cell`) will be removed by
    /// `pop_scope`.
    pub(crate) fn push_scope(&mut self) {
        self.scope_markers.push(self.counter);
        self.loop_bounds_scopes.push(Vec::new());
        self.const_val_scopes.push(Vec::new());
        self.scope_loop_depths.push(self.current_loop_depth);
    }

    /// Mark (or unmark) the variable currently bound to `name` as
    /// non-negative. Keyed by C identifier so the fact dies with its binding:
    /// a shadowing declaration gets a fresh id and never inherits it.
    pub(crate) fn set_nonneg_name(&mut self, name: &str, nonneg: bool) {
        let Some(cid) = self.lookup(name).map(str::to_string) else {
            return;
        };
        if nonneg {
            self.nonneg.insert(cid);
        } else {
            self.nonneg.remove(&cid);
        }
    }

    /// Record a loop-variable upper bound for bounds-check elimination,
    /// attributing it to the current scope so `pop_scope` retires it with
    /// the loop's body scope (outer loop bounds survive nested loops).
    pub(crate) fn set_loop_bound(&mut self, name: String, text: String) {
        self.loop_bounds.insert(name.clone(), text);
        if let Some(scope) = self.loop_bounds_scopes.last_mut() {
            scope.push(name);
        }
    }

    /// Pop all entries whose C identifier was created at or after the
    /// matching `push_scope` marker. Cell derefs (`(*_cellN)`) carry their
    /// creation counter; owner-cell records retire with the same rule.
    /// Captures (`cap_deref`) and globals survive: environments outlive
    /// inner scopes.
    pub(crate) fn pop_scope(&mut self) {
        // Forwarded element texts embed C identifiers that die with the
        // scope — drop all of them (missed opt past the boundary, never
        // a stale read). `array_lens` survives (bare counts need no ids).
        // `loop_bounds` dies with the scope: loop variables are scoped.
        // `flat_backing` and `last_flat_comp` persist: they map zz_value
        // variables to flat buffers that live for the function lifetime.
        self.stack_array_elems.clear();
        self.last_promoted_array = None;
        // `loop_bounds` dies with the scope it was recorded in: loop
        // variables are scoped, but outer loop bounds must survive a nested
        // loop's body scope, so remove only the keys this scope introduced.
        if let Some(keys) = self.loop_bounds_scopes.pop() {
            for k in keys {
                self.loop_bounds.remove(&k);
            }
        }
        // Compile-time constant values belong to the binding that
        // established them; retire the ones introduced by the scope being
        // closed so a fold never reads a stale binding past a merge.
        if let Some(keys) = self.const_val_scopes.pop() {
            for k in keys {
                self.const_vals.remove(&k);
            }
        }
        if let Some(marker) = self.scope_markers.pop() {
            for vec in self.stack.values_mut() {
                vec.retain(|(cid, _)| cid_counter(cid) < marker);
            }
            for vec in self.cell_ptrs.values_mut() {
                vec.retain(|(ctr, _, _)| *ctr < marker);
            }
            self.cell_ptrs.retain(|_, v| !v.is_empty());
            // Non-negative facts belong to the binding that established them;
            // drop the ones introduced by the scope being closed.
            self.nonneg.retain(|cid| cid_counter(cid) < marker);
        }
        // Restore the loop depth in force for the enclosing scope so a
        // nested loop body doesn't leak its depth outward.
        if let Some(depth) = self.scope_loop_depths.pop() {
            self.current_loop_depth = depth;
        }
    }

    /// Record that `name` currently holds an array literal of length `n`.
    pub(crate) fn set_array_len(&mut self, name: &str, n: usize) {
        self.array_lens.insert(name.to_string(), n);
    }

    /// Record that `name` currently holds a dict literal of length `n`.
    pub(crate) fn set_dict_len(&mut self, name: &str, n: usize) {
        self.dict_lens.insert(name.to_string(), n);
    }

    /// Statically-known length of `name` if it was most recently bound to
    /// a dict literal in the current straight-line block.
    pub(crate) fn dict_len(&self, name: &str) -> Option<usize> {
        self.dict_lens.get(name).copied()
    }
    /// Forget any statically-known literal length for `name`. Called when
    /// `name` is reassigned with a non-literal value or aliased into a call.
    /// Top-level globals may be namespaced (`mod.a`) while Assign targets
    /// use the short name (`a`), so remove both the exact key and any
    /// namespaced variant ending in `.{name}`.
    pub(crate) fn invalidate_array_len(&mut self, name: &str) {
        self.array_lens
            .retain(|k, _| k != name && !k.ends_with(&format!(".{name}")));
    }

    /// Forget any statically-known literal length for `name` when it is
    /// reassigned with a non-dict value.
    pub(crate) fn invalidate_dict_len(&mut self, name: &str) {
        self.dict_lens
            .retain(|k, _| k != name && !k.ends_with(&format!(".{name}")));
    }

    /// Statically-known length of `name` if it was most recently bound to
    /// an array literal in the current straight-line block.
    pub(crate) fn array_len(&self, name: &str) -> Option<usize> {
        self.array_lens.get(name).copied()
    }

    /// Drop all literal-length knowledge. Called at control-flow boundaries
    /// (block/loop/branch entries) so a fold never reads a binding that a
    /// merged path could have changed.
    pub(crate) fn clear_array_lens(&mut self) {
        self.array_lens.clear();
        self.dict_lens.clear();
        self.stack_array_elems.clear();
        self.last_promoted_array = None;
    }

    /// Drop all compile-time constant bindings. Called before re-evaluated
    /// loop guards so `const_of` never folds a stale pre-loop binding (e.g.
    /// `x := 1; while x < 10 { x = x + 1 }` would otherwise bake `true` into
    /// the guard and loop forever). Scope bookkeeping (`const_val_scopes`)
    /// is untouched: `pop_scope` retains removals of absent keys harmlessly,
    /// and `set_const_val` re-attributes fresh bindings to the current scope.
    pub(crate) fn clear_const_vals(&mut self) {
        self.const_vals.clear();
    }

    /// Record that `name` currently holds a compile-time constant scalar
    /// value (`ctype`/`text`). Returns the previously recorded value, if any.
    /// Callers should invalidate on any write/call that could mutate `name`.
    pub(crate) fn set_const_val(&mut self, name: &str, val: ConstVal) -> Option<ConstVal> {
        // Attribute this binding to the current scope so pop_scope retires it.
        if let Some(scope) = self.const_val_scopes.last_mut() {
            scope.push(name.to_string());
        }
        self.const_vals.insert(name.to_string(), val)
    }

    /// Return the compile-time constant value bound to `name`, if any.
    pub(crate) fn const_val(&self, name: &str) -> Option<&ConstVal> {
        self.const_vals.get(name)
    }

    /// Forget any compile-time constant value for `name`. Called when `name`
    /// is reassigned with a non-literal value or aliased into a call that may
    /// mutate it. Removes both the exact key and any namespaced variant
    /// ending in `.{name}` (mirrors `invalidate_array_len`).
    pub(crate) fn invalidate_const_val(&mut self, name: &str) {
        self.const_vals
            .retain(|k, _| k != name && !k.ends_with(&format!(".{name}")));
    }

    /// Record that `name` currently holds a pure-scalar array literal:
    /// source element expressions plus their resolved raw C texts/types.
    pub(crate) fn set_stack_array_elems(
        &mut self,
        name: &str,
        elems: Vec<Expr>,
        raw: Vec<(String, &'static str)>,
        declared_cvar: String,
        promoted: bool,
    ) {
        self.stack_array_elems.insert(
            name.to_string(),
            StackArrayEntry {
                elems,
                raw,
                declared_cvar,
                promoted,
            },
        );
    }

    /// C var most recently emitted by the stack-promotion path is tracked
    /// via this slot (see field on [`NameCtx`]); consumed by the next
    /// array-binding record.
    pub(crate) fn take_promoted_array(&mut self, cvar: &str) -> bool {
        if self.last_promoted_array.as_deref() == Some(cvar) {
            self.last_promoted_array = None;
            true
        } else {
            false
        }
    }

    /// Raw `(C text, C type)` for element `idx` of the literal most
    /// recently bound to `name`, or `None` when unknown/out of bounds.
    /// Literal indices only: a dynamic index cannot be statically forwarded.
    pub(crate) fn stack_array_elem(&self, name: &str, idx: i64) -> Option<(String, &'static str)> {
        if idx < 0 {
            return None;
        }
        let entry = self.stack_array_elems.get(name)?;
        entry.raw.get(idx as usize).cloned()
    }

    /// Forget forwarded elements for `name` AND for every binding whose
    /// element expressions mention `name` (reassigning a mentioned name
    /// changes the denoted value). Called on reassignment, on calls
    /// taking the name, and on closure capture of the name.
    pub(crate) fn invalidate_stack_array_elems(&mut self, name: &str) {
        self.stack_array_elems.remove(name);
        self.stack_array_elems.retain(|_, entry| {
            !entry
                .elems
                .iter()
                .any(|e| super::expr::mentions_ident(e, name))
        });
    }
}

/// One active pointer-arithmetic binding for a flat array read loop.
/// `arr[i]` inside the loop emits `*ptr_name` instead of `({arr_cid})[i]`.
/// Bindings are stacked so nested loops shadow outer ones correctly.
#[derive(Clone, Debug)]
pub(crate) struct FlatReadPtr {
    pub arr_cid: String,
    pub ptr_name: String,
    pub idx_name: String,
    #[allow(dead_code)]
    pub elem_ctype: String,
}

/// The lowering context.
pub struct Lowerer {
    pub(crate) reachable_funcs: std::collections::HashSet<String>,
    pub(crate) reachable_natives: std::collections::HashSet<String>,
    /// True when any extern "C" plugin is linked into the program. Plugin
    /// code runs on arbitrary OS threads and can touch state through the
    /// C-ABI, invalidating lock elision (D8). When set, state accesses
    /// always go through the process-global lock.
    pub(crate) has_extern_plugin: bool,
    pub(crate) entry_main: String,
    pub(crate) tp: zz_hir::TypedProgram,
    /// Source location of each top-level/impl function definition, keyed
    /// by dotted function name, for `#line` directives.
    pub(crate) fn_locations: HashMap<String, zz_hir::SourceLoc>,
    /// Result of escape analysis: maps spans to allocation classification.
    #[allow(dead_code)]
    pub(crate) escape: zz_hir::EscapeResult,
    /// Stack of C arena identifiers for loop bodies that own a per-iteration
    /// sub-arena (`_loop_arena<N>`). Non-escaping allocations emitted while a
    /// sub-arena is active are routed to it, so the per-iteration reset can
    /// only ever free objects created inside that iteration — never objects
    /// allocated in an enclosing scope or by an outer loop iteration.
    pub(crate) loop_arenas: std::cell::RefCell<Vec<String>>,
    /// Deferred-expression snippet C code for the function currently being
    /// lowered (one entry per `defer` statement site). Flushed into a LIFO
    /// runner at the end of `emit_function`. Index into this list is the
    /// value stored in the per-function `__defers[]` array.
    pub(crate) defer_slots: std::cell::RefCell<Vec<String>>,
    /// Generated C static functions for closure literals (one per `Expr::Closure`).
    pub(crate) closure_defs: std::cell::RefCell<Vec<String>>,
    /// Forward declarations for closure static functions.
    pub(crate) closure_forward_decls: std::cell::RefCell<Vec<String>>,
    /// Monotonic closure id counter. Allocated BEFORE lowering the body
    /// (not derived from `closure_defs.len()`) so nested closure literals
    /// — which re-enter lowering while the outer literal is being built —
    /// still get unique ids.
    pub(crate) closure_seq: std::cell::Cell<usize>,
    /// True when emitting a call expression whose return value is discarded
    /// (statement position). Enables in-place mutations like `zz_vec_append`
    /// instead of copy-on-write `zz_vec_push`.
    pub(crate) void_context: std::cell::RefCell<bool>,
    /// Name of the current loop arena, if any. Used to emit arena-aware
    /// native calls (e.g. str_cast_arena) inside loops. Forced to `None`
    /// inside green closures (stack arenas cannot survive a suspend).
    pub(crate) current_loop_arena: std::cell::RefCell<Option<String>>,
    /// Active flat-array read pointer bindings for the current loop body.
    /// Each entry maps `(arr_cid, idx_name)` to a C pointer name. A binding
    /// is pushed before emitting a `for i in 0..len(arr) { arr[i] }` body
    /// and popped after, so nested loops and post-loop code never see a
    /// stale pointer.
    pub(crate) flat_read_ptrs: std::cell::RefCell<Vec<FlatReadPtr>>,
    /// Loop induction variables known to start at 0 (from `x := 0` /
    /// `x = 0` before the loop). Used by `Expr::While` pointer-arithmetic
    // emission to initialize `T *ptr = arr + 0` safely. Cleared at loop
    /// boundaries so stale entries never leak into unrelated loops.
    pub(crate) zero_init_loop_vars: std::cell::RefCell<std::collections::HashSet<String>>,
    /// Flag set when a `while` read-pointer binding was pushed, so the
    /// binding can be popped after the loop body is emitted.
    pub(crate) while_read_ptr_pop: std::cell::Cell<bool>,
    /// Nesting depth of the loop currently being lowered. Hoisting
    /// optimizations (closure hoisting, string-accumulator hoisting) only
    /// fire at depth 1 so code accumulated in a nested loop body never
    /// leaks into an enclosing loop's pre/post code.
    pub(crate) loop_depth: std::cell::Cell<usize>,
    /// Nesting depth of *any* loop (`for` or `while`) currently being
    /// lowered. Unlike [`loop_depth`](Self::loop_depth), this gates local
    /// cleanup attributes: body-declared locals are released by
    /// `loop_scope_end` at the end of every iteration, so attaching a
    /// function-scope `cleanup(zz_release)` to them would double-free.
    pub(crate) loop_scope_depth: std::cell::Cell<usize>,
    /// Set while lowering the arguments of a native call. Natives borrow
    /// their arguments (they never retain or release them), so Ident
    /// arguments should be passed bare instead of `zz_clone`d — a clone
    /// would bump the refcount with nothing to drop it, leaking the share.
    pub(crate) native_call_args: std::cell::Cell<bool>,
    /// Set when the current argument will be *adopted* by the callee
    /// (`zz_vec_append` takes ownership of a `ZZ_MUTABLE_STR` builder
    /// without cloning). When set, f-string lowering skips the
    /// freeze+clone+release cycle and passes the mutable builder straight
    /// to the callee — the array owns it after the call.
    /// Consumed at `emit_expr` entry so nested expressions never see it.
    pub(crate) adopt_arg: std::cell::Cell<bool>,
    /// Set for the next `emit_expr` when the value is consumed by a
    /// *retaining* runtime helper (`zz_vec_append`, `zz_object_set_field`)
    /// rather than taking ownership. An f-string builder is a scoped local
    /// with `cleanup(zz_release)`, so it must be passed bare here: the
    /// helper retains its own share and the cleanup drops the builder's.
    /// Returning an owned `zz_clone` instead would leak that share.
    /// Consumed at `emit_expr` entry so nested expressions never see it.
    pub(crate) fmt_borrow: std::cell::Cell<bool>,
    /// When set, flat-array push skips the per-iteration grow guard
    /// because `emit_for` pre-reserved capacity for the whole loop.
    pub(crate) skip_flat_push_grow: std::cell::Cell<bool>,
    /// Names of string accumulators already hoisted into a pre-loop builder,
    /// so we don't emit duplicate builder inits for the same accumulator.
    pub(crate) accumulated_names: std::cell::RefCell<std::collections::HashSet<String>>,
    /// True for the single outermost `emit_expr` of a statement-level
    /// value (Decl/Assign RHS, Expr statement). Lets the call lowerer
    /// recognize a suspendable call in direct yield position for the
    /// green transform. Consumed (reset) by every `emit_expr` entry, so
    /// nested calls never observe it.
    pub(crate) stmt_direct: std::cell::Cell<bool>,
    /// When set, the list-comprehension flat-storage fast path may produce a
    /// raw `T *` buffer. Only the `Decl` handler — the sole consumer of
    /// `last_flat_comp` — sets this, so every other context (global init,
    /// assignment, return, call argument) lowers the comprehension to a boxed
    /// `zz_array` and stays type-correct.
    pub(crate) flat_comp_ok: std::cell::Cell<bool>,
    /// Active green (suspendable) transform state, if a green closure
    /// body is being emitted. See `green.rs`.
    pub(crate) green: std::cell::RefCell<Option<crate::green::GreenCtx>>,
    /// Nesting depth of state-read batching. When > 0, `emit_state_read`
    /// skips individual lock/unlock and the outermost caller is responsible
    /// for emitting a single lock/unlock around the whole expression.
    pub(crate) state_read_batch_depth: std::cell::Cell<u32>,
    /// Nesting depth of `atomic { }` blocks being emitted. Incremented
    /// before the body and decremented after `zz_state_unlock()`, so `return`
    /// inside an `atomic { }` can emit the matching unlock(s) before
    /// transferring control (the post-body unlock is unreachable on that path).
    pub(crate) atomic_depth: std::cell::Cell<u32>,
    /// When true, the generated C omits the embedded runtime sources
    /// (`RUNTIME_C`) and only includes headers (`RUNTIME_H`). The C runtime
    /// is linked from a precompiled static library (`libzz_rt.a`) instead.
    pub(crate) precompiled: bool,
    /// Selective-import aliases: bare name → canonical dotted native
    /// (`rts` → `std.fs.read_to_string` from
    /// `import std.fs(read_to_string as rts)`; `sin` → `std.math.sin`
    /// from `import std.math(sin)`; whole-module wildcard members too).
    /// Built from the program's `import` statements so bare and aliased
    /// calls lower to the same runtime function as the VM resolves.
    pub(crate) import_fn_aliases: std::collections::HashMap<String, String>,
    /// Module head aliases: `f` → `std.fs` from `import std.fs as f`, so
    /// `f.read_to_string(...)` lowers canonically.
    pub(crate) import_ns_aliases: std::collections::HashMap<String, String>,
    /// Scalar-specialized user functions: ZZ names whose return is a plain
    /// scalar (`int`/`float`/`bool`, no defaults/generics, no captured
    /// params). Each gets an unboxed `zz_fn_<m>_u` C variant. Scalar params
    /// are passed as raw C scalars; refcounted params pass as `zz_value*`.
    /// `scalar_mask[i]` is true when param `i` is scalar (raw), false when
    /// refcounted (`zz_value*`). Scalar-provable call sites route to `_u`.
    /// Computed once in `new`.
    pub specialized: std::collections::HashSet<String>,
    /// Expected C return type while lowering a `_u` body (`None` in boxed
    /// functions). `Return` and tail-value emitters consult it to emit raw
    /// scalar returns instead of boxed `zz_value`s.
    pub(crate) unboxed_ret: std::cell::RefCell<Option<&'static str>>,
    /// Module globals computed once in `new` (was: rescanned from all
    /// top-level statements per emitted function — O(F·S)). Same data as
    /// [`Self::collect_globals`], shared by seeding and partitioning.
    pub(crate) global_list: Vec<(String, String, String, Option<zz_checker::Type>)>,
    /// Global ZZ names as a set, computed once (was: rebuilt per function
    /// and per closure literal for capture analysis).
    pub(crate) global_set: std::collections::HashSet<String>,
    /// Module-level `state` binding names (bare names, e.g. `hits`), computed
    /// once in `new`. State bindings live in their own file-scope globals
    /// (`zz_state_<mangled>`) accessed under the process-global state lock,
    /// separate from the `zz_global_*` plain-global table.
    pub(crate) state_set: std::collections::HashSet<String>,
    /// Module-level `state` declarations: (ZZ name, C global id), computed
    /// once in `new`. Used to emit `static zz_value zz_state_<mangled>;`
    /// declarations and top-level initialization.
    pub(crate) state_list: Vec<(String, String)>,
    /// Scalar-specialized callees as (name, C ret, arity, scalar_mask),
    /// computed once (was: refiltered from `specialized` per emitted
    /// function). `scalar_mask[i]` is true when param `i` is scalar.
    pub(crate) scalar_fn_list: Vec<(String, &'static str, usize, Vec<bool>)>,
    /// Generic functions that need monomorphization for concrete scalar
    /// type arguments: (ZZ function name, concrete ZZ type args).
    /// Collected during `emit_call` when a generic function is called with
    /// raw-provable scalar arguments. Emitted after all regular functions
    /// in `lower()`.
    pub(crate) monomorphizations_needed:
        std::cell::RefCell<std::collections::HashSet<(String, Vec<zz_checker::Type>)>>,
    /// Monomorphized functions already emitted: (ZZ function name, concrete
    /// ZZ type args). Prevents duplicate emission.
    pub(crate) monomorphized_emitted:
        std::cell::RefCell<std::collections::HashSet<(String, Vec<zz_checker::Type>)>>,
    /// Per-parameter read-only verdicts for user functions (name →
    /// one bool per signature parameter, in order), computed once in
    /// `new` by [`param_escape::analyze`]. A read-only parameter never
    /// lets its storage outlive the call, so callers may borrow (pass
    /// the live local instead of a retained share) instead of cloning.
    pub(crate) readonly_params: std::collections::HashMap<String, Vec<bool>>,
    /// For an impl method currently being lowered: the C lvalue that holds
    /// the current value of `self` inside the body (the local copy `{cid}`
    /// for a plain receiver, or the cell deref `(*_cellN)` for a captured
    /// receiver). Used to copy `self` back to the caller's storage
    /// (`*self = {lvalue}`) at every return and at fall-through so method
    /// mutations on `self` persist to the receiver (`c.inc()` mutating `c`).
    /// `None` for regular (non-impl) functions.
    pub(crate) impl_self_lvalue: std::cell::RefCell<Option<String>>,
    /// For an impl method call lowering a boxed receiver (`c.inc()` where
    /// `c` is a `zz_value`): the `(home, raw)` pair — the original boxed
    /// `zz_value` lvalue and the raw struct temp it was unboxed into. After
    /// the method runs, the mutated `raw` is boxed back and assigned to
    /// `home` so receiver mutations persist (`c.count` keeps its new value).
    /// `None` when the receiver is already raw (writes back via `*self`)
    /// or for non-impl calls.
    pub(crate) impl_self_writeback: std::cell::RefCell<Option<(String, String)>>,
    /// Names of types that implement at least one user trait. They always
    /// use the boxed `zz_value` representation so a trait dispatcher can
    /// forward `&args[0]` to the concrete method (`zz_value *self`).
    pub(crate) trait_impl_types: std::collections::HashSet<String>,
    /// Unit-emission mode: definitions/prototypes use external linkage so
    /// per-module translation units link together. Off = single-TU
    /// `static` (byte-identical legacy output).
    pub(crate) unit_mode: std::cell::Cell<bool>,
    /// Weak-emission mode: definitions/prototypes carry
    /// `__attribute__((weak))` instead of plain external linkage. Used by
    /// `zz_stdlib_native` so a program that also lowers the same stdlib
    /// module as its own unit links cleanly: the program's strong
    /// definition wins and weak duplicates never collide.
    pub(crate) weak_linkage: std::cell::Cell<bool>,
    /// Skip entry glue (`zz_main`/`zz_call_main`) when true. Used by
    /// `zz_stdlib_native` so stdlib modules don't define entry points
    /// that conflict with user programs.
    pub(crate) skip_entry_glue: std::cell::Cell<bool>,
    /// Reachable stdlib natives that lack a C runtime implementation and
    /// were lowered to the `zz_unimplemented_native("name")` shim during
    /// this lowering pass. Collected so the build can fail before clang
    /// with a clear `BuildError::UnimplementedNative` instead of emitting
    /// a runtime-abort shim (#715).
    pub(crate) unimplemented_natives: std::cell::RefCell<Vec<String>>,
    /// Extern plugin calls whose signatures cannot cross the C ABI boundary
    /// and were silently lowered to `zz_unit()` during this lowering pass.
    /// Collected so the build can fail before clang instead of emitting a
    /// program that silently drops computation (#716).
    pub(crate) extern_degraded: std::cell::RefCell<Vec<String>>,
}

impl Lowerer {
    pub fn new(
        reachable_funcs: std::collections::HashSet<String>,
        reachable_natives: std::collections::HashSet<String>,
        entry_main: String,
        tp: zz_hir::TypedProgram,
    ) -> Self {
        // Per-parameter read-only masks widen the escape analysis: an
        // argument passed to a position the callee never retains can stay
        // on the arena instead of being forced to ARC heap.
        let readonly_params = super::param_escape::analyze(&tp.program, &tp.funcs, &tp.structs);
        let escape = zz_hir::escape_analyze_with(&tp, &readonly_params);
        let (import_fn_aliases, import_ns_aliases) = Self::collect_import_aliases(&tp);
        // Must exist before `compute_specialized`/`collect_globals`, which
        // consult `is_unboxed_struct` for layout decisions.
        let trait_impl_types: std::collections::HashSet<String> =
            tp.trait_impls.values().flatten().cloned().collect();
        let mut fn_locations: HashMap<String, zz_hir::SourceLoc> = HashMap::new();
        for stmt in tp.stmts() {
            match stmt {
                Stmt::Func { name, node_id, .. } => {
                    if let Some(loc) = tp.source_locations.get(node_id) {
                        fn_locations.insert(name.join("."), loc.clone());
                    }
                }
                Stmt::Impl { name, methods, .. } => {
                    let tname = name.join(".");
                    for m in methods {
                        if let Stmt::Func {
                            name: mname,
                            node_id,
                            ..
                        } = m
                        {
                            if let Some(loc) = tp.source_locations.get(node_id) {
                                fn_locations
                                    .insert(format!("{tname}.{}", mname.join(".")), loc.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let mut lowerer = Lowerer {
            reachable_funcs,
            reachable_natives,
            has_extern_plugin: false,
            entry_main,
            tp,
            fn_locations,
            escape,
            import_fn_aliases,
            import_ns_aliases,
            specialized: std::collections::HashSet::new(),
            unboxed_ret: std::cell::RefCell::new(None),
            loop_arenas: std::cell::RefCell::new(Vec::new()),
            defer_slots: std::cell::RefCell::new(Vec::new()),
            closure_defs: std::cell::RefCell::new(Vec::new()),
            closure_forward_decls: std::cell::RefCell::new(Vec::new()),
            closure_seq: std::cell::Cell::new(0),
            void_context: std::cell::RefCell::new(false),
            current_loop_arena: std::cell::RefCell::new(None),
            flat_read_ptrs: std::cell::RefCell::new(Vec::new()),
            zero_init_loop_vars: std::cell::RefCell::new(std::collections::HashSet::new()),
            while_read_ptr_pop: std::cell::Cell::new(false),
            stmt_direct: std::cell::Cell::new(false),
            flat_comp_ok: std::cell::Cell::new(false),
            green: std::cell::RefCell::new(None),
            precompiled: false,
            global_list: Vec::new(),
            global_set: std::collections::HashSet::new(),
            state_set: std::collections::HashSet::new(),
            state_list: Vec::new(),
            scalar_fn_list: Vec::new(),
            monomorphizations_needed: std::cell::RefCell::new(std::collections::HashSet::new()),
            monomorphized_emitted: std::cell::RefCell::new(std::collections::HashSet::new()),
            readonly_params,
            trait_impl_types,
            unit_mode: std::cell::Cell::new(false),
            weak_linkage: std::cell::Cell::new(false),
            skip_entry_glue: std::cell::Cell::new(false),
            impl_self_lvalue: std::cell::RefCell::new(None),
            impl_self_writeback: std::cell::RefCell::new(None),
            unimplemented_natives: std::cell::RefCell::new(Vec::new()),
            extern_degraded: std::cell::RefCell::new(Vec::new()),
            loop_depth: std::cell::Cell::new(0),
            loop_scope_depth: std::cell::Cell::new(0),
            native_call_args: std::cell::Cell::new(false),
            adopt_arg: std::cell::Cell::new(false),
            fmt_borrow: std::cell::Cell::new(false),
            skip_flat_push_grow: std::cell::Cell::new(false),
            state_read_batch_depth: std::cell::Cell::new(0),
            atomic_depth: std::cell::Cell::new(0),
            accumulated_names: std::cell::RefCell::new(std::collections::HashSet::new()),
        };
        lowerer.specialized = lowerer.compute_specialized();
        lowerer.global_list = lowerer.collect_globals();
        lowerer.global_set = lowerer.tp.bindings.keys().cloned().collect();
        lowerer.scalar_fn_list = lowerer.compute_scalar_fn_list();
        // Collect state decls separately: they live in zz_state_* globals,
        // not zz_global_*.
        let mut state_list = Vec::new();
        let mut state_set = std::collections::HashSet::new();
        for stmt in lowerer.tp.stmts() {
            if let Stmt::Decl { name, is_state, .. } = stmt {
                if *is_state {
                    let cid = Lowerer::state_cid(&name.name);
                    state_list.push((name.name.clone(), cid));
                    state_set.insert(name.name.clone());
                }
            }
        }
        lowerer.state_list = state_list;
        lowerer.state_set = state_set;
        lowerer
    }

    /// (name, C ret, arity, scalar_mask) for every specialized function.
    /// Pure function of `specialized` + checker sigs; hoisted out of
    /// per-function seeding. `scalar_mask[i]` is true when param `i` is
    /// scalar (raw C type), false when refcounted (`zz_value*`).
    fn compute_scalar_fn_list(&self) -> Vec<(String, &'static str, usize, Vec<bool>)> {
        let mut out = Vec::new();
        for fname in &self.specialized {
            if let Some(sig) = self.tp.funcs.get(fname) {
                if let Some(ret) = Self::scalar_ctype(&sig.ret) {
                    let mut scalar_mask = Vec::with_capacity(sig.params.len());
                    for (_, t) in &sig.params {
                        scalar_mask.push(Self::scalar_ctype(t).is_some());
                    }
                    out.push((fname.clone(), ret, sig.params.len(), scalar_mask));
                }
            }
        }
        out
    }

    /// Check if `e` is a struct field read that yields a raw C scalar
    /// (int64_t/double/bool). Returns (raw_c_text, c_type) if so.
    /// Handles flat-array element fields (`arr[k].x`) and unboxed struct
    /// local fields (`p.x`). The free-function `scalar_operant_type`/`c`
    /// cannot handle these because they lack access to `self` (the Lowerer)
    /// to resolve struct types from C type strings.
    pub(crate) fn field_read_scalar(
        &self,
        e: &Expr,
        names: &NameCtx,
    ) -> Option<(String, &'static str)> {
        match e {
            Expr::Field { obj, name, .. } => {
                // Flat array element field: `arr[k].field`
                if let Expr::Index {
                    obj: arr_obj,
                    index,
                    ..
                } = obj.as_ref()
                {
                    if let Expr::Ident { name: arr_name, .. } = arr_obj.as_ref() {
                        if let Some(sname) =
                            self.flat_array_from_ptr(names.lookup_type(arr_name).unwrap_or(""))
                        {
                            let ctype_str = format!("zz_struct_{}", sname);
                            if let Some(ft) = self.field_type_from_struct(&ctype_str, name) {
                                let t = match ft {
                                    "int64_t" => "int64_t",
                                    "double" => "double",
                                    "bool" => "bool",
                                    _ => return None,
                                };
                                let idx_text = match index.as_ref() {
                                    Expr::Ident { name: idx_name, .. } => {
                                        names.lookup(idx_name).unwrap_or(idx_name).to_string()
                                    }
                                    Expr::Int { value, .. } => value.to_string(),
                                    _ => return None,
                                };
                                let arr_cid = names.lookup(arr_name).map(str::to_string)?;
                                return Some((format!("({arr_cid})[{idx_text}].{name}"), t));
                            }
                        }
                    }
                }
                // Unboxed struct local field: `p.field`
                if let Expr::Ident { name: obj_name, .. } = obj.as_ref() {
                    // SROA: if `p` is a flat struct loop var, rewrite
                    // `p.x` to `({arr})[_idx].x` directly, avoiding the
                    // per-iteration struct copy.
                    if let Some((arr_cid, idx_var, elem_ctype)) =
                        names.flat_struct_loop_vars.get(obj_name)
                    {
                        let idx_text = names.lookup(idx_var).unwrap_or(idx_var).to_string();
                        if let Some(ft) = self.field_type_from_struct(elem_ctype, name) {
                            let t = match ft {
                                "int64_t" => "int64_t",
                                "double" => "double",
                                "bool" => "bool",
                                _ => return None,
                            };
                            return Some((format!("({arr_cid})[{idx_text}].{name}"), t));
                        }
                    }
                    let ctype = names.lookup_type(obj_name).unwrap_or("");
                    if ctype.starts_with("zz_struct_") {
                        if let Some(ft) = self.field_type_from_struct(ctype, name) {
                            let t = match ft {
                                "int64_t" => "int64_t",
                                "double" => "double",
                                "bool" => "bool",
                                _ => return None,
                            };
                            let cid = names.lookup(obj_name).map(str::to_string)?;
                            return Some((format!("({cid}).{name}"), t));
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Recover the raw C text + scalar type of a flat scalar array read
    /// (`arr[i]` on `int64_t *` / `double *` / `bool *`). The `Index`
    /// lowering boxes int/float reads as `zz_int((arr)[i])` /
    /// `zz_float(...)` and leaves bool reads raw, so strip the wrapper when
    /// present. Used by the Binary arithmetic path to keep `sum + arr[i]` in
    /// raw C instead of boxed `zz_binop`.
    pub(crate) fn flat_index_read_scalar(
        &self,
        e: &Expr,
        emitted: &str,
        names: &NameCtx,
    ) -> Option<(String, &'static str)> {
        let Expr::Index { obj, .. } = e else {
            return None;
        };
        let elem = match obj.as_ref() {
            Expr::Ident { name, .. } => names.lookup_type(name)?.strip_suffix(" *")?,
            // Nested flat rows: `rows[i][j]` lowers to a row-handle load plus a
            // raw element read, then boxes it the same way a scalar flat read
            // is boxed. Recover that raw text so arithmetic on matrix elements
            // stays raw C instead of boxing through `zz_binop`.
            Expr::Index { obj: root, .. } => {
                let Expr::Ident { name, .. } = root.as_ref() else {
                    return None;
                };
                if names.lookup_type(name)? != "zz_flat_row *" {
                    return None;
                }
                names.flat_row_inner.get(name)?
            }
            _ => return None,
        };
        let t: &'static str = match elem {
            "int64_t" => "int64_t",
            "double" => "double",
            "bool" => "bool",
            _ => return None,
        };
        for prefix in ["zz_int(", "zz_float(", "zz_bool("] {
            if let Some(inner) = emitted
                .strip_prefix(prefix)
                .and_then(|s| s.strip_suffix(')'))
            {
                return Some((inner.to_string(), t));
            }
        }
        Some((emitted.to_string(), t))
    }

    /// Linkage keyword for emitted definitions/prototypes: `static` for
    /// the single-TU path, empty (external linkage) for per-module units,
    /// `__attribute__((weak))` for the precompiled stdlib archive (weak so
    /// a program's own strong definition of the same module wins without a
    /// linker `--allow-multiple-definition` flag, which zig cc rejects).
    pub(crate) fn link_kw(&self) -> &'static str {
        if self.weak_linkage.get() {
            "__attribute__((weak))"
        } else if self.unit_mode.get() {
            ""
        } else {
            "static"
        }
    }

    /// Enable precompiled runtime mode: the generated C omits `RUNTIME_C`
    /// (the embedded runtime sources) and only includes headers. The
    /// runtime is linked from a precompiled `libzz_rt.a` instead.
    pub fn set_precompiled(&mut self, v: bool) {
        self.precompiled = v;
    }

    /// Set unit mode: when true, emitted definitions/prototypes use external
    /// linkage (no `static`) so functions can be called across translation
    /// units. Used by `zz_stdlib_native` to build `libzz_stdlib.a`.
    pub fn set_unit_mode(&mut self, v: bool) {
        self.unit_mode.set(v);
    }

    /// Set weak-emission mode: definitions/prototypes use
    /// `__attribute__((weak))`. Implies external linkage, so it is set
    /// together with [`Self::set_unit_mode`] by `zz_stdlib_native`.
    pub fn set_weak_linkage(&mut self, v: bool) {
        self.weak_linkage.set(v);
    }

    /// Set skip-entry-glue mode: when true, the generated C omits `zz_main`
    /// and `zz_call_main`. Used by `zz_stdlib_native` so stdlib modules
    /// don't define entry points that conflict with user programs.
    pub fn set_skip_entry_glue(&mut self, v: bool) {
        self.skip_entry_glue.set(v);
    }

    /// True when the program may run task threads: loop-top
    /// `zz_safepoint()` courtesy yields exist so sibling AOT task
    /// threads get scheduled on quantum expiry. Programs without
    /// concurrency skip them entirely, letting clang see a pure loop
    /// and fold tight scalar reductions to closed form (Rust parity
    /// on `sum 0..N`). Omission is always *correct* — the safepoint
    /// never suspends the C frame, it only yields the OS thread —
    /// so the gate is deliberately broad (any task/chan/spawn use, or
    /// any extern "C" plugin linked, since plugin code runs on
    /// arbitrary OS threads and can touch state through the C-ABI).
    pub(crate) fn needs_safepoint(&self) -> bool {
        // nolock_selftest feature: keep cooperative safepoints on so task
        // scheduling still works, but disable the state lock itself via
        // needs_state_lock() (state accesses run lock-free in the selftest).
        if cfg!(feature = "nolock_selftest") {
            return self.has_extern_plugin
                || self
                    .reachable_natives
                    .iter()
                    .any(|n| n.contains("task") || n.contains("chan") || n.contains("spawn"));
        }
        self.has_extern_plugin
            || self
                .reachable_natives
                .iter()
                .any(|n| n.contains("task") || n.contains("chan") || n.contains("spawn"))
    }

    /// Mark that any extern "C" plugin is linked into the program. Plugin
    /// code runs on arbitrary OS threads and can touch state through the
    /// C-ABI, so state lock elision (D8) must be disabled.
    pub fn set_has_extern_plugin(&mut self, val: bool) {
        self.has_extern_plugin = val;
    }

    /// True when state accesses must go through the process-global lock.
    /// When no `task`/`chan`/`spawn` native is reachable in the whole program
    /// (`needs_safepoint() == false`), state compiles to a plain static with
    /// no lock and no atomics (D8 lock elision).
    ///
    /// Under `nolock_selftest` the lock is disabled entirely (selftest only):
    // state accesses run lock-free so that batching is verified to be
    // required for atomicity (readers should observe torn snapshots).
    pub(crate) fn needs_state_lock(&self) -> bool {
        if cfg!(feature = "nolock_selftest") {
            return false;
        }
        self.needs_safepoint()
    }

    /// Emit code to read a `state` binding into a fresh temp, conditionally
    /// under the lock. Returns nothing (pushes the temp name into `out` as
    /// an expression fragment). `tmp` is the temp variable name; callers
    /// should use `names.fresh(...)`.
    pub(crate) fn emit_state_read(
        &self,
        cid: &str,
        flag: &str,
        name: &str,
        tmp: &str,
        out: &mut String,
    ) {
        if self.state_read_batch_depth.get() > 0 || self.atomic_depth.get() > 0 {
            // Inside a batched read or an `atomic { }` body: the lock is
            // already held (batched region outermost caller, or global
            // lock via `zz_state_global_lock`), so just emit the read
            // without lock/unlock. Mirrors VM `map_mut()` direct access
            // when `state_lock_depth > 0`.
            out.push_str(&format!(
                "    zz_value {tmp} = zz_state_load_checked(&{cid}, &{flag}, \"{name}\");\n"
            ));
        } else if self.needs_state_lock() {
            out.push_str(&format!(
                "    zz_state_read_lock(\"{name}\");\n    zz_value {tmp} = zz_state_load_checked(&{cid}, &{flag}, \"{name}\");\n    zz_state_read_unlock(\"{name}\");\n"
            ));
        } else {
            out.push_str(&format!(
                "    zz_value {tmp} = zz_state_load_checked(&{cid}, &{flag}, \"{name}\");\n"
            ));
        }
    }

    /// Emit code to write `val` into a `state` binding, conditionally under
    /// the lock. Sets the init flag after the write.
    pub(crate) fn emit_state_write(
        &self,
        cid: &str,
        flag: &str,
        name: &str,
        val: &str,
        out: &mut String,
    ) {
        if self.atomic_depth.get() > 0 {
            // Inside an `atomic { }` body: the global lock is already held,
            // so write directly without per-stripe locking (mirrors VM
            // `map_mut()` direct access when `state_lock_depth > 0`).
            out.push_str(&format!("    {cid} = zz_clone({val});\n    {flag} = 1;\n"));
        } else if self.needs_state_lock() {
            out.push_str(&format!(
                "    zz_state_write_lock(\"{name}\");\n    {cid} = zz_clone({val});\n    {flag} = 1;\n    zz_state_write_unlock(\"{name}\");\n"
            ));
        } else {
            out.push_str(&format!("    {cid} = zz_clone({val});\n    {flag} = 1;\n"));
        }
    }

    /// Emit code for a state read-modify-write (compound assign), one lock
    /// acquisition when locking is enabled, else plain access. The `rhs`
    /// expression is already on the value stack / in `val`; `cur` holds the
    /// previous value read under the lock.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_state_rmw(
        &self,
        cid: &str,
        flag: &str,
        name: &str,
        tmp_cur: &str,
        op_sym: &str,
        rhs: &str,
        out: &mut String,
    ) {
        if self.atomic_depth.get() > 0 {
            // Inside an `atomic { }` body: the global lock is already held,
            // so access the map directly (mirrors VM `map_mut()` when
            // `state_lock_depth > 0`).
            out.push_str(&format!(
                "    zz_value {tmp_cur} = zz_state_load_checked(&{cid}, &{flag}, \"{name}\");\n    {cid} = zz_clone(zz_binop({op_sym}, {tmp_cur}, {rhs}));\n    {flag} = 1;\n"
            ));
        } else if self.needs_state_lock() {
            out.push_str(&format!(
                "    zz_state_write_lock(\"{name}\");\n    zz_value {tmp_cur} = zz_state_load_checked(&{cid}, &{flag}, \"{name}\");\n    {cid} = zz_clone(zz_binop({op_sym}, {tmp_cur}, {rhs}));\n    {flag} = 1;\n    zz_state_write_unlock(\"{name}\");\n"
            ));
        } else {
            out.push_str(&format!(
                "    zz_value {tmp_cur} = zz_state_load_checked(&{cid}, &{flag}, \"{name}\");\n    {cid} = zz_clone(zz_binop({op_sym}, {tmp_cur}, {rhs}));\n    {flag} = 1;\n"
            ));
        }
    }

    /// True when `e` itself (not its bodies) reads any `state` binding,
    /// the checker (Z0019) and the VM (`StateBatchBegin`/`End`).
    pub(crate) fn expr_reads_state_direct(&self, e: &Expr) -> bool {
        !zz_frontend::ast::expr_state_reads(e, &|n| self.state_set.contains(n)).is_empty()
    }

    /// True when `e` is a pure region that reads state: the whole expression
    /// (or call cell) can be evaluated under one lock acquisition.
    pub(crate) fn state_region_pure(&self, e: &Expr) -> bool {
        if self.state_read_batch_depth.get() > 0 || !self.needs_state_lock() {
            return false;
        }
        (zz_frontend::ast::expr_is_pure(e) || zz_frontend::ast::call_cell_is_pure(e))
            && self.expr_reads_state_direct(e)
    }

    /// Emit `e`, wrapping all state reads in a single lock acquisition so that
    /// multiple state reads within one pure region are atomic (no yield
    /// between them). Returns the C expression string for `e`.
    pub(crate) fn emit_expr_stateful(
        &self,
        e: &Expr,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        // The per-region wrapper in `emit_expr` owns the lock discipline now
        // (R1/R2); a statement-level expression is just a sequence of
        // regions.
        self.emit_expr(e, names, out)
    }

    /// Split a dotted reference whose root is a `state` binding into the
    /// binding name and its field path: `["cfg", "x"]` → `("cfg", ["x"])`.
    /// Returns `None` when the whole name is a state binding (no field) or
    /// nothing in `parts` names state.
    pub(crate) fn state_field_path(&self, parts: &[String]) -> Option<(String, Vec<String>)> {
        (1..parts.len()).rev().find_map(|k| {
            let prefix = parts[..k].join(".");
            self.state_set
                .contains(&prefix)
                .then(|| (prefix, parts[k..].to_vec()))
        })
    }

    /// `(cid, init_flag)` for `target` when it names a `state` binding
    /// (bare or dotted), else `None`.
    pub(crate) fn state_target_ids(&self, target: &Expr) -> Option<(String, String)> {
        let name = match target {
            Expr::Ident { name, .. } => name.clone(),
            Expr::Path { parts, .. } => parts.join("."),
            _ => return None,
        };
        if !self.state_set.contains(&name) {
            return None;
        }
        let cid = Lowerer::state_cid(&name);
        let flag = format!("{}_init", cid);
        Some((cid, flag))
    }

    /// Emit an expression for storage into a `state` slot (always a
    /// `zz_value`). Unboxed struct values are boxed into a runtime object
    /// first: the slot cannot hold a raw C struct, and field reads
    /// (`cfg.x`) plus display go through the boxed accessor. Everything
    /// else takes the normal lowering path.
    pub(crate) fn emit_state_value(
        &self,
        value: &Expr,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        match self.struct_box_name(value, names) {
            Some(sname) => self.emit_boxed_value(&sname, value, names, out),
            None => self.emit_expr(value, names, out),
        }
    }

    /// Emit a loop-top cooperative safepoint when the program uses
    /// concurrency; otherwise emit nothing (see [`Self::needs_safepoint`]).
    pub(crate) fn emit_safepoint(&self, out: &mut String, indent: &str) {
        if self.needs_safepoint() {
            out.push_str(&format!("{indent}zz_safepoint();\n"));
        }
    }

    /// Record a straight-line `name := [e0, e1, …]` / `name = […]`
    /// binding for index forwarding when every element resolves to a
    /// raw C scalar in the current scope. Drops the entry (plus any
    /// entries mentioning the name) otherwise, so a later read never
    /// forwards through a non-scalar or out-of-scope element.
    ///
    /// Skipped in green closures (frame-cell lifetimes + resume labels
    /// are out of scope for this opt) and for captured names (a nested
    /// closure may mutate them between record and read).
    pub(crate) fn record_array_elems(
        &self,
        name: &str,
        elems: &[Expr],
        emitted_val: &str,
        names: &mut NameCtx,
    ) {
        names.invalidate_stack_array_elems(name);
        if self.green_active() {
            return;
        }
        if names.capture_set.contains(name) {
            return;
        }
        let mut raw = Vec::with_capacity(elems.len());
        for e in elems {
            // Totality: forwarding re-executes the element per read, so
            // potentially-trapping divisions must stay with the array
            // construction (which always executes). Non-trapping
            // literals and pure arithmetic forward freely.
            if !elem_is_total(e) {
                return;
            }
            let t = match scalar_operand_type(e, names) {
                Some(t) if t == "int64_t" || t == "double" || t == "bool" => t,
                _ => return,
            };
            let c = match scalar_operand_c(e, names) {
                Some(c) => c,
                _ => return,
            };
            raw.push((c, t));
        }
        // The binding's live C local (for release elision) plus whether
        // the RHS took the stack-promotion path (matched against the
        // emitted var, so heap/arena literals read unpromoted).
        let Some(declared) = names.lookup(name).map(|s| s.to_string()) else {
            return;
        };
        let promoted = names.take_promoted_array(emitted_val);
        names.set_stack_array_elems(name, elems.to_vec(), raw, declared, promoted);
    }

    /// C scalar type for a plain ZZ scalar (`int`/`float`/`bool`).
    /// Anything else (strings, containers, options, structs, …) is boxed.
    pub(crate) fn scalar_ctype(ty: &zz_checker::Type) -> Option<&'static str> {
        match ty {
            zz_checker::Type::Int => Some("int64_t"),
            zz_checker::Type::Float => Some("double"),
            zz_checker::Type::Bool => Some("bool"),
            _ => None,
        }
    }

    /// Find a top-level function body by ZZ name (impl methods live under
    /// `Impl` items and are never specialized, so only `Func` items count).
    pub(crate) fn find_body(
        &self,
        fname: &str,
    ) -> Option<(&[zz_frontend::ast::Param], &zz_frontend::ast::Block)> {
        for stmt in self.tp.stmts() {
            if let Stmt::Func {
                name, params, body, ..
            } = stmt
            {
                if name.join(".") == fname {
                    return Some((params, body));
                }
            }
        }
        None
    }

    /// Compute the scalar-specialized set: reachable user functions whose
    /// return is a plain scalar (`int`/`float`/`bool`, no defaults/generics,
    /// non-extern, non-method, no params captured by nested closures).
    /// Scalar params are passed raw; refcounted params pass as `zz_value*`.
    /// Captured params live in heap cells — the `_u` fast path needs plain
    /// scalar locals.
    fn compute_specialized(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        // Sort for deterministic behavior across runs/platforms.
        let mut names: Vec<&String> = self.reachable_funcs.iter().collect();
        names.sort();
        for fname in names {
            // Stdlib functions keep the boxed path — their `_u` scalar
            // variants are not defined in user programs (resolve from
            // libzz_stdlib.a instead) and would be undefined symbols.
            if is_stdlib_cname(fname) {
                continue;
            }
            let Some(sig) = self.tp.funcs.get(fname) else {
                continue;
            };
            if sig.is_extern || !sig.generics.is_empty() {
                continue;
            }
            if sig.has_default.iter().any(|d| *d) {
                continue;
            }
            if self.is_impl_method(fname) {
                continue;
            }
            // Return must be scalar; params may be mixed (scalar → raw,
            // refcounted → zz_value*). Build the per-param scalar mask.
            if Self::scalar_ctype(&sig.ret).is_none() {
                continue;
            }
            let mut scalar_mask: Vec<bool> = Vec::with_capacity(sig.params.len());
            for (_, t) in &sig.params {
                scalar_mask.push(Self::scalar_ctype(t).is_some());
            }
            // Captured params would need heap cells: boxed path only.
            // (The set may also name the function itself on recursion or
            // globals — only captures of actual params matter here.)
            if let Some((params, body)) = self.find_body(fname) {
                let param_names: Vec<String> = params.iter().map(|p| p.name.name.clone()).collect();
                let caps = self.body_capture_set(&param_names, body);
                if caps.iter().any(|c| param_names.contains(c)) {
                    continue;
                }
            } else {
                // No ZZ body (should not happen for reachable user funcs):
                // stay boxed rather than emitting a dangling `_u` decl.
                continue;
            }
            out.insert(fname.clone());
        }
        out
    }

    /// Seed a fresh `NameCtx` with the scalar-specialized signatures so
    /// `scalar_operand_type` recognizes specialized calls anywhere
    /// (function bodies, top-level code, closures).
    pub(crate) fn seed_scalar_fns(&self, names: &mut NameCtx) {
        for (fname, ret, arity, mask) in &self.scalar_fn_list {
            names
                .scalar_fn_sigs
                .insert(fname.clone(), (*ret, *arity, false, mask.clone()));
        }
    }

    /// C return type of a specialized function, or `None`.
    pub(crate) fn specialized_ret(&self, fname: &str) -> Option<&'static str> {
        if !self.specialized.contains(fname) {
            return None;
        }
        self.tp
            .funcs
            .get(fname)
            .and_then(|sig| Self::scalar_ctype(&sig.ret))
    }

    /// Field accessor unboxing a boxed `zz_value` of C scalar type `ctype`
    /// (`int64_t` → `.i`, `double` → `.f`, `bool` → `.b`).
    pub(crate) fn scalar_field(ctype: &str) -> &'static str {
        match ctype {
            "double" => "f",
            "bool" => "b",
            _ => "i",
        }
    }

    /// Emit `val` (already-lowered C for `e`) as a raw scalar of C type
    /// `expected`: raw scalars pass through (with a cast on a known type
    /// mismatch), boxed values unbox through the matching union field.
    /// Mirrors the `Decl` scalar-initializer discipline.
    pub(crate) fn unbox_for_return(
        &self,
        e: &Expr,
        val: String,
        names: &NameCtx,
        expected: &'static str,
    ) -> String {
        if let Some((raw, t)) = crate::context::raw_scalar_text(e, &val, names) {
            // Known type mismatch (mixed int/float functions): convert
            // explicitly rather than returning the wrong C type.
            if t != expected {
                return format!("({expected})({raw})");
            }
            return raw;
        }
        format!("({val}).{}", Self::scalar_field(expected))
    }

    /// Implicit tail value when a body yields none: `zz_unit()` boxed,
    /// scalar zero in `_u` functions (which must return a C scalar).
    pub(crate) fn ret_unit(&self) -> &'static str {
        match *self.unboxed_ret.borrow() {
            Some("double") => "0.0",
            Some("bool") => "false",
            Some(_) => "0",
            None => "zz_unit()",
        }
    }

    /// Wrap an already-boxed `zz_value` C expression for an unboxed return
    /// of the active `_u` type (used where the source expression is gone,
    /// e.g. the `__tail` temp): direct union-field read, no call.
    /// Passes through unchanged outside `_u` bodies.
    pub(crate) fn ret_unbox(&self, boxed: String) -> String {
        let expected = (*self.unboxed_ret.borrow()).unwrap_or("zz_value");
        if expected == "zz_value" {
            return boxed;
        }
        format!("({boxed}).{}", Self::scalar_field(expected))
    }

    /// Build the selective/module import alias maps from the program's
    /// `import` statements (kept through DCE for exactly this purpose).
    ///
    /// - `import std.fs(read_to_string as rts)` → `rts` ⇒
    ///   `std.fs.read_to_string`
    /// - `import std.math(sin)` → `sin` ⇒ `std.math.sin`
    /// - `import std.math(*)` → every direct `std.math.*` member ⇒ itself
    /// - `import std.fs as f` → head `f` ⇒ `std.fs`
    ///
    /// First registration wins (mirrors the loader, where an earlier
    /// import shadows a later one for the same bare name).
    fn collect_import_aliases(
        tp: &zz_hir::TypedProgram,
    ) -> (HashMap<String, String>, HashMap<String, String>) {
        let mut fns: HashMap<String, String> = HashMap::new();
        let mut nss: HashMap<String, String> = HashMap::new();
        for stmt in tp.stmts() {
            let Stmt::Import {
                path, alias, items, ..
            } = stmt
            else {
                continue;
            };
            let head = path.join(".");
            if let Some(a) = alias {
                nss.entry(a.clone()).or_insert_with(|| head.clone());
            } else if items.is_empty() && path.len() >= 2 {
                // Full-module import without `as`: bind the bare last segment
                // to the canonical dotted namespace (mirrors the VM's
                // import_aliases). `import collect.commands` → `commands` →
                // `collect.commands` so that `commands.all()` resolves to
                // `collect.commands.all` instead of the bodyless alias
                // spelling. #404
                if let Some(last) = path.last() {
                    nss.entry(last.clone()).or_insert_with(|| head.clone());
                }
            }
            for item in items {
                match item {
                    ImportItem::Wildcard { .. } => {
                        let prefix = format!("{head}.");
                        for k in zz_stdlib::stdlib_funcs().keys() {
                            if let Some(rest) = k.strip_prefix(&prefix) {
                                if !rest.contains('.') {
                                    fns.entry(rest.to_string()).or_insert_with(|| k.clone());
                                }
                            }
                        }
                    }
                    ImportItem::Named { name, alias, .. } => {
                        let target = alias.as_ref().unwrap_or(name);
                        // Canonical mirrors the loader: `std.*` imports use
                        // the full head (`std.fs.read`), local-file imports
                        // use the last segment (`math_utils.double` for
                        // `helpers.math_utils`). Register the loader form so
                        // bare calls resolve to the real body.
                        let canonical = if head.starts_with("std.") || head == "std" {
                            format!("{head}.{name}")
                        } else if let Some(last) = path.last() {
                            format!("{last}.{name}")
                        } else {
                            format!("{head}.{name}")
                        };
                        fns.entry(target.clone()).or_insert(canonical);
                    }
                }
            }
        }
        (fns, nss)
    }

    /// Check if an expression span is classified as non-escaping (arena-safe).
    #[allow(dead_code)]
    pub(crate) fn is_non_escaping(&self, span: zz_frontend::span::Span) -> bool {
        self.escape
            .classes
            .get(&span)
            .map(|c| *c == zz_hir::AllocClass::NonEscaping)
            .unwrap_or(false)
    }

    /// Check if an expression span is classified as escaping (needs ARC).
    #[allow(dead_code)]
    pub(crate) fn is_escaping(&self, span: zz_frontend::span::Span) -> bool {
        self.escape
            .classes
            .get(&span)
            .map(|c| *c == zz_hir::AllocClass::Escaping)
            .unwrap_or(false)
    }

    /// Check if an expression span is classified as static (read-only global).
    #[allow(dead_code)]
    pub(crate) fn is_static(&self, span: zz_frontend::span::Span) -> bool {
        self.escape
            .classes
            .get(&span)
            .map(|c| *c == zz_hir::AllocClass::Static)
            .unwrap_or(false)
    }

    /// Check if an expression span is classified as function-lifetime but
    /// not iteration-lifetime (`NonEscapingOuter`). Such values may use the
    /// function arena but must never be placed in a resettable loop arena.
    pub(crate) fn is_non_escaping_outer(&self, span: zz_frontend::span::Span) -> bool {
        self.escape
            .classes
            .get(&span)
            .map(|c| *c == zz_hir::AllocClass::NonEscapingOuter)
            .unwrap_or(false)
    }

    /// Check if an expression produces a string value. Used to detect string
    /// concatenation for arena-aware allocation in loops.
    pub(crate) fn is_string_expr(&self, expr: &Expr, names: &NameCtx) -> bool {
        match expr {
            Expr::Str { .. } => true,
            Expr::Ident { name, .. } => {
                // Boxed strings carry C type `zz_value`, never `"string"`,
                // so `lookup_type` can't detect them. Use the checker type
                // recorded at declaration (`Type::Str`) instead — this is
                // what makes `s = s + <string variable>` fold into the
                // in-place `zz_str_append_str` append chain.
                names.checker_types.get(name) == Some(&zz_checker::Type::Str)
            }
            Expr::Path { parts, .. } => {
                let joined = parts.join(".");
                names.checker_types.get(&joined) == Some(&zz_checker::Type::Str)
            }
            // A string `+` chain is only as arena-routable as its weakest
            // link: without recursing here, `s + f(x) + t` lowers its middle
            // cat through the heap path whose temporaries are never released
            // (GB-scale leak in loops). Either string side suffices.
            Expr::Binary {
                op: zz_frontend::ast::BinOp::Add,
                left,
                right,
                ..
            } => self.is_string_expr(left, names) || self.is_string_expr(right, names),
            // `str(x)` conversions produce fresh heap strings; routing the
            // enclosing cat to the arena bounds the chain (the small conv
            // temp itself still frees with its scope — see follow-up note
            // on take-flag managed cats for zero-leak chains).
            Expr::Call { callee, .. } => matches!(
                callee.as_ref(),
                Expr::Ident { name, .. } if name == "str" || name == "std.str"
            ),
            // F-strings always produce a fresh immutable `ZZ_STR`. Treating
            // them as strings lets `s = s + f"{x}"` fold into the in-place
            // append chain instead of copying the whole accumulator per
            // iteration (the O(N^2) mandelbrot row bug).
            Expr::Fmt { .. } => true,
            _ => false,
        }
    }

    /// Choose the arena for an allocation site.
    ///
    /// Allocation strategy, in priority order:
    ///   1. A span classified as `Static` goes to the module-level
    ///      `_static_arena` (lives for process lifetime, no ARC overhead).
    ///   2. A span classified as `Escaping` must use the heap
    ///      (ARC) — never an arena, since the object outlives the scope.
    ///   3. Inside a loop body whose sub-arena is reset every iteration,
    ///      non-escaping allocations go to that sub-arena so the buffer is
    ///      reused across iterations with zero heap growth.
    ///   4. Otherwise, non-escaping allocations go to the per-function
    ///      arena (`_func_arena`), freed in O(1) at function return.
    ///
    /// Anything that escapes uses the heap. (Green closures always heap:
    /// stack arenas cannot survive a suspend.)
    ///
    /// Returns the C arena identifier (without `&`) or None for heap.
    pub(crate) fn arena_for(&self, span: zz_frontend::span::Span) -> Option<String> {
        // Green closures run heap-only: stack arenas cannot survive a
        // suspend (the C frame returns to the trampoline).
        if self.green_active() {
            return None;
        }
        if self.is_escaping(span) {
            return None;
        }
        // Static (read-only global constants): module-level static arena.
        if self.is_static(span) {
            return Some("_static_arena".to_string());
        }
        // Only route to _func_arena if explicitly classified as NonEscaping.
        // Unclassified spans (e.g. tail return expressions whose span was
        // never inserted into result.classes) default to heap to avoid
        // returning dangling arena pointers after _func_arena is destroyed.
        if self.is_non_escaping_outer(span) {
            // Outlives the enclosing block but not the function: the function
            // arena is exact, and a loop arena would free it too early.
            return Some("_func_arena".to_string());
        }
        if !self.is_non_escaping(span) {
            return None;
        }
        // Innermost loop sub-arena takes priority (reset per iteration).
        if let Some(arena_name) = self.loop_arenas.borrow().last() {
            return Some(arena_name.clone());
        }
        // Function-level arena: every NonEscaping allocation in a function
        // body is bump-allocated here and reclaimed in O(1) at return via
        // the `cleanup(zz_arena_destroy)` attribute on `_func_arena`.
        Some("_func_arena".to_string())
    }

    /// Open a loop-body scope. Returns a marker for `loop_scope_end`.
    /// Body-declared locals retire at iteration end (see below).
    pub(crate) fn loop_scope_begin(&self, names: &mut NameCtx) -> usize {
        names.push_scope();
        names.counter
    }

    /// Close a loop-body scope opened by `loop_scope_begin`: release every
    /// plain `zz_value` local the body declared, then pop the scope.
    ///
    /// Without this, heap values created per iteration (e.g. a 1MB string
    /// built inside an outer passes/retry loop) accumulate without bound
    /// (~1MB/pass measured): the C local dies each iteration but its heap
    /// never frees. Arena/stack values need no release; scalars and raw
    /// structs are filtered by C type; closure cells (heap-shared with
    /// potentially outliving closures) never take this path (their C ids
    /// are deref exprs, not plain `vN` locals).
    ///
    /// Soundness: stores and calls take clone/temp shares, so a body local
    /// always keeps its own share — releasing it cannot dangle the
    /// container. Move-convention takes reset the slot to unit (a no-op
    /// release). Releases run in reverse creation order so LIFO sharing
    /// balances. Skipped in green closures (frame cells cannot be freed
    /// mid-task; a suspend must observe intact slots).
    pub(crate) fn loop_scope_end(&self, names: &mut NameCtx, out: &mut String, marker: usize) {
        if !self.green_active() {
            let mut doomed: Vec<(usize, String)> = Vec::new();
            for stack_vec in names.stack.values() {
                for (cid, ctype) in stack_vec.iter() {
                    if ctype == "zz_value" && cid.starts_with('v') {
                        let n = cid_counter(cid);
                        if n >= marker {
                            doomed.push((n, cid.clone()));
                        }
                    }
                }
            }
            doomed.sort();
            doomed.dedup();
            // Stack-promoted arrays with a live entry were never
            // mutated, aliased into a call, or captured (any of those
            // drops the entry): header + scalar items live on the C
            // stack, so `zz_release` is a proven no-op. Skipping it
            // also unpins the dead construction for clang's DCE.
            let mut skip: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for entry in names.stack_array_elems.values() {
                if entry.promoted {
                    skip.insert(entry.declared_cvar.as_str());
                }
            }
            for (_, cid) in doomed.iter().rev() {
                if skip.contains(cid.as_str()) {
                    continue;
                }
                out.push_str(&format!("    zz_release(&{cid});\n"));
            }
        }
        names.pop_scope();
    }

    /// Returns the C constructor call for an array, routing through the
    /// arena variant when the expression is classified as non-escaping.
    #[allow(dead_code)] // used by experimental array-construction paths
    pub(crate) fn emit_array_new(&self, span: zz_frontend::span::Span) -> String {
        match self.arena_for(span) {
            Some(arena) => format!("zz_array_new_arena_sized(&{arena}, 0)"),
            None => "zz_array_new()".to_string(),
        }
    }

    /// Returns the C constructor call for a dict, routing through the
    /// arena variant when the expression is classified as non-escaping.
    #[allow(dead_code)] // reserved for dict-construction paths
    pub(crate) fn emit_dict_new(&self, span: zz_frontend::span::Span) -> String {
        match self.arena_for(span) {
            Some(arena) => format!("zz_dict_new_arena(&{arena})"),
            None => "zz_dict_new()".to_string(),
        }
    }

    /// Returns the C constructor call for a string literal, routing through
    /// the arena variant when the expression is classified as non-escaping.
    #[allow(dead_code)] // reserved for dynamic string allocation (concat results)
    pub(crate) fn emit_str_new(
        &self,
        s: &str,
        len: usize,
        span: zz_frontend::span::Span,
    ) -> String {
        match self.arena_for(span) {
            Some(arena) => format!("zz_str_new_arena({s}, {len}, &{arena})"),
            None => format!("zz_str_new({s}, {len})"),
        }
    }

    /// Check if a struct type is unboxed (all scalar or nested unboxed struct fields).
    /// Cycle-safe: a struct that (transitively) contains itself can never
    /// be inline — recursion forces the boxed (reference) layout. Without
    /// the guard, `struct N { kid: N }` would overflow the compiler stack
    /// when the unboxed set is collected, whether or not N is ever built.
    pub(crate) fn is_unboxed_struct(&self, name: &str) -> bool {
        // A type used as a trait implementor always uses the boxed
        // `zz_value` representation: the per-(trait, method) dispatcher
        // forwards `&args[0]` straight to `zz_fn_<Type>_<method>`, which
        // only type-checks when the receiver is `zz_value *self`.
        if self.trait_impl_types.contains(name) {
            return false;
        }
        let mut visiting = std::collections::HashSet::new();
        self.unboxed_inner(name, &mut visiting)
    }

    fn unboxed_inner(&self, name: &str, visiting: &mut std::collections::HashSet<String>) -> bool {
        // Trait implementors are boxed (see `is_unboxed_struct`), so a
        // struct embedding one cannot be inline either.
        if self.trait_impl_types.contains(name) {
            return false;
        }
        if !visiting.insert(name.to_string()) {
            return false;
        }
        let ok = match self.tp.structs.get(name) {
            Some(sig) => sig.fields.iter().all(|(_, ty)| {
                self.is_scalar_type(ty)
                    || matches!(ty, zz_checker::Type::Struct(inner, _)
                        if self.unboxed_inner(inner, visiting))
            }),
            None => false,
        };
        visiting.remove(name);
        ok
    }

    /// Check if a type is scalar (can be unboxed).
    pub(crate) fn is_scalar_type(&self, ty: &zz_checker::Type) -> bool {
        matches!(
            ty,
            zz_checker::Type::Int | zz_checker::Type::Float | zz_checker::Type::Bool
        )
    }

    /// Infer the C scalar element type of a `push` argument. Returns `Some`
    /// only for expressions whose type is statically known (int literals,
    /// int ident, raw int/float/bool arithmetic). Returns `None` for anything
    /// else (closures, strings, structs, calls).
    pub(crate) fn infer_scalar_push_ctype(
        &self,
        arg: &zz_frontend::ast::Expr,
        names: &NameCtx,
    ) -> Option<String> {
        match arg {
            Expr::Int { .. } => Some("int64_t".to_string()),
            Expr::Float { .. } => Some("double".to_string()),
            Expr::Bool { .. } => Some("bool".to_string()),
            Expr::Ident { name, .. } => names
                .lookup_type(name)
                .and_then(|t| match t {
                    "int64_t" => Some("int64_t".to_string()),
                    "double" => Some("double".to_string()),
                    "bool" => Some("bool".to_string()),
                    _ => None,
                })
                .or_else(|| self.checked_scalar_ctype(arg, names)),
            Expr::Binary {
                op: _, left, right, ..
            } => {
                let ltype = self.infer_scalar_push_ctype(left, names);
                let rtype = self.infer_scalar_push_ctype(right, names);
                match (ltype.as_deref(), rtype.as_deref()) {
                    (Some("int64_t"), Some("int64_t")) => Some("int64_t".to_string()),
                    (Some("double"), Some("double"))
                    | (Some("int64_t"), Some("double"))
                    | (Some("double"), Some("int64_t")) => Some("double".to_string()),
                    (Some("bool"), Some("bool")) => Some("bool".to_string()),
                    _ => self.checked_scalar_ctype(arg, names),
                }
            }
            Expr::StructInit { name, .. } => {
                if self.is_unboxed_struct(name) {
                    Some(format!("zz_struct_{}", mangle(name)))
                } else {
                    None
                }
            }
            _ => self.checked_scalar_ctype(arg, names),
        }
    }

    /// Element C type implied by the checker's inferred type of `e`, when it
    /// is a scalar or an unboxed struct.
    ///
    /// The syntactic arms above only see literals and locally-typed
    /// identifiers, which misses the common `arr = vec.push(arr, <expr>)`
    /// shapes where `<expr>` is a loop variable, an arithmetic chain, or an
    /// index read. Those still have a *proven* scalar type in the checker, so
    /// the flat layout can store them unboxed (`push_elem` unboxes boxed
    /// operands on the way in). Anything else — arrays, strings, boxed
    /// structs, unknown inference — yields `None` and keeps the array boxed.
    fn checked_scalar_ctype(&self, e: &zz_frontend::ast::Expr, names: &NameCtx) -> Option<String> {
        match self.ty_at(names, e.span())? {
            zz_checker::Type::Int => Some("int64_t".to_string()),
            zz_checker::Type::Float => Some("double".to_string()),
            zz_checker::Type::Bool => Some("bool".to_string()),
            zz_checker::Type::Struct(name, _) if self.is_unboxed_struct(name) => {
                Some(format!("zz_struct_{}", mangle(name)))
            }
            _ => None,
        }
    }

    /// Convert a checker type to C type string.
    pub(crate) fn type_to_c(&self, ty: &zz_checker::Type) -> String {
        match ty {
            zz_checker::Type::Int => "int64_t".to_string(),
            zz_checker::Type::Float => "double".to_string(),
            zz_checker::Type::Bool => "bool".to_string(),
            zz_checker::Type::Void => "void".to_string(),
            zz_checker::Type::Ptr { mutable, inner } => {
                let base = self.c_abi_base(inner);
                if *mutable {
                    format!("{base} *")
                } else if base == "void" {
                    "const void *".to_string()
                } else {
                    format!("const {base} *")
                }
            }
            zz_checker::Type::Struct(name, _) => {
                if self.is_unboxed_struct(name) {
                    format!("zz_struct_{}", mangle(name))
                } else {
                    "zz_value".to_string()
                }
            }
            zz_checker::Type::Enum(name, _) => {
                if self.is_variable_enum(name) {
                    self.enum_c_type(name)
                } else {
                    "zz_value".to_string()
                }
            }
            _ => "zz_value".to_string(),
        }
    }

    /// C type for a *flat* array (contiguous unboxed buffer), or `None`
    /// when the element type is not flat-representable.
    ///
    /// Kept separate from [`Self::type_to_c`] on purpose: `type_to_c` is
    /// also used for struct-field and method-receiver C types, where an
    /// array field must stay boxed (`zz_value`). Only globals proven safe
    /// by [`crate::param_escape::flat_global_arrays`] use this helper.
    pub(crate) fn flat_array_c_type(&self, ty: &zz_checker::Type) -> Option<String> {
        let zz_checker::Type::Array(inner) = ty else {
            return None;
        };
        match inner.as_ref() {
            zz_checker::Type::Int => Some("int64_t *".to_string()),
            zz_checker::Type::Float => Some("double *".to_string()),
            zz_checker::Type::Bool => Some("bool *".to_string()),
            zz_checker::Type::Struct(name, _) if self.is_unboxed_struct(name) => {
                Some(format!("zz_struct_{} *", mangle(name)))
            }
            _ => None,
        }
    }

    /// True when `ctype` is a flat-array pointer produced by
    /// [`Self::flat_array_c_type`] (scalar or unboxed-struct buffer).
    pub(crate) fn is_flat_array_ctype(ctype: &str) -> bool {
        matches!(ctype, "int64_t *" | "double *" | "bool *" | "zz_flat_row *")
            || (ctype.starts_with("zz_struct_") && ctype.ends_with(" *"))
    }

    /// C identifier for a module-level global: `zz_global_<mangled>`.
    pub(crate) fn global_cid(zz_name: &str) -> String {
        format!("zz_global_{}", mangle(zz_name))
    }

    /// C identifier for a module-level `state` binding: `zz_state_<mangled>`.
    pub(crate) fn state_cid(zz_name: &str) -> String {
        format!("zz_state_{}", mangle(zz_name))
    }

    /// Names visible as C globals (module-level bindings). Closure free
    /// variables matching these need no environment cell.
    /// Names in `block` captured by a nested closure literal: bindings for
    /// these must be heap-cell-allocated so environments share them.
    pub(crate) fn body_capture_set(
        &self,
        params: &[String],
        block: &zz_frontend::ast::Block,
    ) -> std::collections::HashSet<String> {
        zz_hir::captured_in_block(params, block, &self.global_set)
    }

    /// Same as [`body_capture_set`](Self::body_capture_set) for closure
    /// bodies that are bare expressions rather than blocks.
    pub(crate) fn expr_capture_set(
        &self,
        params: &[String],
        body: &zz_frontend::ast::Expr,
    ) -> std::collections::HashSet<String> {
        zz_hir::captured_in_expr(params, body, &self.global_set)
    }

    /// Locals of `block` that may be lowered as flat (unboxed) arrays.
    /// See [`crate::param_escape::flat_array_locals`] for the contract.
    pub(crate) fn body_flat_locals(
        &self,
        block: &zz_frontend::ast::Block,
        names: &mut NameCtx,
    ) -> std::collections::HashSet<String> {
        let mut flat_names =
            crate::param_escape::flat_array_locals(block, &|n: &str| self.is_unboxed_struct(n));
        self.infer_flat_from_push_usage(block, &mut flat_names, names);

        // Infer flat arrays from `ty: None` declarations (`name := []`)

        flat_names
    }

    /// Scan `block` (recursively into nested blocks) for `name := []`
    /// declarations whose pushes reveal a flat element type: every push
    /// (`name.push(x)`, `name = vec.push(name, x)`, …) must carry an argument
    /// with a statically known scalar or unboxed-struct C type. Adds
    /// qualifying names to `flat_names` and records their element types in
    /// `flat_scalar_types`.
    ///
    /// Runs before any statement of the body is emitted, so local bindings
    /// are not in scope yet: an element type is only known for literals and
    /// `StructInit`s. The second gate — [`crate::param_escape::untyped_flat_uses_ok`]
    /// — requires every mention of the name to be an operation the inferred
    /// flat layout implements (this layout has no boxed fallback).
    fn infer_flat_from_push_usage(
        &self,
        block: &zz_frontend::ast::Block,
        flat_names: &mut std::collections::HashSet<String>,
        names: &mut NameCtx,
    ) {
        let mut candidates: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut bad: std::collections::HashSet<String> = std::collections::HashSet::new();

        Self::collect_ty_none_arrays(block, &mut candidates, flat_names);

        if candidates.is_empty() {
            return;
        }

        self.scan_pushes(block, &mut candidates, &mut bad, names);

        let cand_map: std::collections::HashMap<String, bool> = candidates
            .iter()
            .filter(|(_, elem_type)| !elem_type.is_empty())
            .map(|(name, elem_type)| (name.clone(), !elem_type.starts_with("zz_struct_")))
            .collect();

        // Type-eligible row elements: candidates whose pushes revealed a
        // scalar element type. Struct rows are not handled by the nested
        // lowering, so they never qualify here.
        let scalar_elem: std::collections::HashMap<String, String> = candidates
            .iter()
            .filter(|(name, elem_type)| {
                !bad.contains(*name)
                    && !elem_type.is_empty()
                    && !elem_type.starts_with("zz_struct_")
            })
            .map(|(name, elem_type)| (name.clone(), elem_type.clone()))
            .collect();

        // Flat *row* arrays: `a := []` whose every push appends an in-scope
        // candidate row local. Candidates that phase 1 rejected are scanned
        // here too: an unknown push argument is exactly the row shape.
        let row_cands: std::collections::HashSet<String> = candidates
            .keys()
            .filter(|n| !scalar_elem.contains_key(*n))
            .cloned()
            .collect();
        let (mut rows, row_elems) = if row_cands.is_empty() || scalar_elem.is_empty() {
            (
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            )
        } else {
            crate::param_escape::untyped_flat_rows_uses_ok(block, &scalar_elem, &row_cands)
        };

        // Fixpoint: a row array is only representable while every element it
        // pushes stays flat, and a scalar array may be pushed into a row
        // array only once that row array is final (otherwise the push would
        // feed a raw `T *` into a boxed `zz_value` slot). Dropping a row can
        // disqualify its element arrays, which can drop more rows, so iterate
        // until stable — each pass removes at least one name.
        let mut scalars: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        loop {
            let row_set: std::collections::HashSet<String> = rows.keys().cloned().collect();
            let bad_uses = if row_set.is_empty() {
                crate::param_escape::untyped_flat_uses_ok(block, &cand_map)
            } else {
                crate::param_escape::untyped_flat_uses_ok_with_rows(block, &cand_map, &row_set)
            };
            scalars.clear();
            for (name, elem_type) in &candidates {
                if !bad.contains(name) && !bad_uses.contains(name) && !elem_type.is_empty() {
                    scalars.insert(name.clone(), elem_type.clone());
                }
            }
            let dropped: Vec<String> = rows
                .keys()
                .filter(|outer| {
                    row_elems
                        .get(*outer)
                        .is_some_and(|elems| elems.iter().any(|e| !scalars.contains_key(e)))
                })
                .cloned()
                .collect();
            if dropped.is_empty() {
                break;
            }
            for outer in dropped {
                rows.remove(&outer);
            }
        }

        for (name, elem_type) in scalars {
            flat_names.insert(name.clone());
            names.flat_scalar_types.insert(name, elem_type);
        }
        for (name, inner) in rows {
            flat_names.insert(name.clone());
            names.flat_rows.insert(name.clone());
            names.flat_row_inner.insert(name, inner);
        }
    }

    /// True for the function-form push callees `vec.push` and
    /// `std.vec.push`.
    fn is_vec_push_path(parts: &[String]) -> bool {
        matches!(parts, [m, p] if m == "vec" && p == "push")
            || matches!(parts, [s, m, p] if s == "std" && m == "vec" && p == "push")
    }

    /// Collect `name := []` (ty: None, empty array literal) declarations.
    fn collect_ty_none_arrays(
        block: &zz_frontend::ast::Block,
        candidates: &mut std::collections::HashMap<String, String>,
        flat_names: &std::collections::HashSet<String>,
    ) {
        for stmt in &block.stmts {
            match stmt {
                Stmt::Decl {
                    ty: None,
                    name,
                    value: Expr::Array { elems, .. },
                    ..
                } => {
                    if elems.is_empty() && !flat_names.contains(&name.name) {
                        candidates.insert(name.name.clone(), String::new());
                    }
                }
                Stmt::For { body, .. } => {
                    Self::collect_ty_none_arrays(body, candidates, flat_names);
                }
                Stmt::Expr(Expr::Block(b)) => {
                    Self::collect_ty_none_arrays(b, candidates, flat_names);
                }
                Stmt::Expr(Expr::If { then, els, .. }) => {
                    Self::collect_ty_none_arrays(then, candidates, flat_names);
                    if let Some(Expr::Block(b)) = els.as_deref() {
                        Self::collect_ty_none_arrays(b, candidates, flat_names);
                    }
                }
                Stmt::Expr(Expr::While { body, .. }) => {
                    Self::collect_ty_none_arrays(body, candidates, flat_names);
                }
                _ => {}
            }
        }
    }

    /// Scan all statements (recursively) for `name.push(...)` usage and
    /// disqualify candidates with incompatible argument types.
    ///
    /// Both push spellings are in-place mutations of the same array and both
    /// must be seen: the statement form `name.push(x)` and the take-and-store
    /// assignment `name = vec.push(name, x)` (also `name = name.push(x)`).
    /// Missing the assignment form used to leave every inferred array with an
    /// empty element type — boxed, even when every element is a literal.
    fn scan_pushes(
        &self,
        block: &zz_frontend::ast::Block,
        candidates: &mut std::collections::HashMap<String, String>,
        bad: &mut std::collections::HashSet<String>,
        names: &mut NameCtx,
    ) {
        for stmt in &block.stmts {
            match stmt {
                Stmt::Expr(Expr::Call { callee, args, .. }) => {
                    // Three push spellings reach the lowering:
                    // - `vec.push(arr, x)` / `std.vec.push(arr, x)` (function
                    //   form; the receiver is `args[0]`, the element `args[1]`)
                    // - `arr.push(x)` (method form)
                    // - `ns.push(arr, x)` (two-part path; only candidates are
                    //   considered, so a namespace head never matches)
                    let (push_name, elem, malformed) = match callee.as_ref() {
                        Expr::Path { parts, .. } if Self::is_vec_push_path(parts) => {
                            let target = match args.first() {
                                Some(Expr::Ident { name, .. }) => name.clone(),
                                _ => String::new(),
                            };
                            (target, args.get(1), args.len() != 2)
                        }
                        Expr::Path { parts, .. } if parts.len() == 2 && parts[1] == "push" => {
                            (parts[0].clone(), args.first(), args.len() != 1)
                        }
                        Expr::Field {
                            obj, name: mname, ..
                        } if mname == "push" => match obj.as_ref() {
                            Expr::Ident { name: obj_name, .. } => {
                                (obj_name.clone(), args.first(), args.len() != 1)
                            }
                            _ => (String::new(), None, false),
                        },
                        _ => (String::new(), None, false),
                    };
                    if push_name.is_empty() || !candidates.contains_key(&push_name) {
                        continue;
                    }
                    if malformed {
                        bad.insert(push_name);
                        continue;
                    }
                    let Some(arg) = elem else {
                        bad.insert(push_name);
                        continue;
                    };
                    self.note_push_elem(&push_name, arg, candidates, bad, names);
                }
                Stmt::Assign { target, value, .. } => {
                    let Expr::Ident { name: tname, .. } = target else {
                        continue;
                    };
                    if !candidates.contains_key(tname) {
                        continue;
                    }
                    let Expr::Call {
                        callee,
                        args,
                        named,
                        ..
                    } = value
                    else {
                        continue;
                    };
                    if !named.is_empty() {
                        continue;
                    }
                    if let Some(arg) = Self::self_push_arg(tname, callee, args) {
                        self.note_push_elem(tname, arg, candidates, bad, names);
                    }
                }
                Stmt::For { body, .. } => {
                    self.scan_pushes(body, candidates, bad, names);
                }
                Stmt::Expr(Expr::Block(b)) => {
                    self.scan_pushes(b, candidates, bad, names);
                }
                Stmt::Expr(Expr::If { then, els, .. }) => {
                    self.scan_pushes(then, candidates, bad, names);
                    if let Some(Expr::Block(b)) = els.as_deref() {
                        self.scan_pushes(b, candidates, bad, names);
                    }
                }
                Stmt::Expr(Expr::While { body, .. }) => {
                    self.scan_pushes(body, candidates, bad, names);
                }
                _ => {}
            }
        }
    }

    /// Element expression of the self-append assignment forms
    /// `name = vec.push(name, e)` / `name = std.vec.push(name, e)` /
    /// `name = name.push(e)`. Other assignment shapes return `None` (the use
    /// scan judges them), and only a same-name receiver counts — a push into
    /// a *different* array must not teach `name` an element type.
    fn self_push_arg<'e>(name: &str, callee: &Expr, args: &'e [Expr]) -> Option<&'e Expr> {
        let fn_push = match callee {
            Expr::Ident { name: cname, .. } => cname == "vec.push" || cname == "std.vec.push",
            Expr::Path { parts, .. } => Self::is_vec_push_path(parts),
            _ => false,
        };
        if fn_push {
            return match args {
                [Expr::Ident { name: recv, .. }, arg] if recv == name => Some(arg),
                _ => None,
            };
        }
        let method_push = match callee {
            Expr::Path { parts, .. } => parts.len() == 2 && parts[0] == name && parts[1] == "push",
            Expr::Field {
                obj, name: mname, ..
            } => {
                mname == "push"
                    && matches!(obj.as_ref(), Expr::Ident { name: recv, .. } if recv == name)
            }
            _ => false,
        };
        if method_push && args.len() == 1 {
            return args.first();
        }
        None
    }

    /// Record the element C type `arg` implies for `push_name`, or disqualify
    /// the candidate when the type is unknown (a local that is out of scope at
    /// body prelude) or conflicts with an earlier push.
    fn note_push_elem(
        &self,
        push_name: &str,
        arg: &Expr,
        candidates: &mut std::collections::HashMap<String, String>,
        bad: &mut std::collections::HashSet<String>,
        names: &mut NameCtx,
    ) {
        let Some(elem_type) = self.infer_scalar_push_ctype(arg, names) else {
            bad.insert(push_name.to_string());
            return;
        };
        // First push wins; mixed element types disqualify.
        match candidates.get_mut(push_name) {
            Some(existing) if existing.is_empty() => *existing = elem_type,
            Some(existing) if *existing == elem_type => {}
            _ => {
                bad.insert(push_name.to_string());
            }
        }
    }

    /// Emit a heap cell allocation + initialization for a captured binding.
    /// `init` is the already-lowered (and scalar-unboxed, if applicable)
    /// initializer value of C type `ctype`.
    pub(crate) fn emit_cell_alloc(&self, ptr: &str, ctype: &str, init: &str, out: &mut String) {
        out.push_str(&format!(
            "    {ctype} *{ptr} = ({ctype}*)malloc(sizeof({ctype}));\n"
        ));
        out.push_str(&format!("    *{ptr} = {init};\n"));
    }

    /// Collect module-level globals from top-level `Decl` statements
    /// and top-level destructuring declarations.
    /// Returns sorted (zz_name, C id, C type, checker type) tuples.
    /// Types come from `tp.bindings` (checker-resolved); fallback zz_value.
    pub(crate) fn collect_globals(
        &self,
    ) -> Vec<(String, String, String, Option<zz_checker::Type>)> {
        use zz_frontend::ast::Stmt;
        fn destructure_names(pat: &Pattern, into: &mut Vec<String>) {
            match pat {
                Pattern::Binding { name, .. } => {
                    if !into.contains(&name.name) {
                        into.push(name.name.clone());
                    }
                }
                Pattern::Tuple { pats, .. } => {
                    for p in pats {
                        destructure_names(p, into);
                    }
                }
                _ => {}
            }
        }
        let mut names: Vec<String> = Vec::new();
        let mut state_names: Vec<String> = Vec::new();
        for stmt in self.tp.stmts() {
            match stmt {
                Stmt::Decl { name, is_state, .. } => {
                    if *is_state {
                        if !state_names.contains(&name.name) {
                            state_names.push(name.name.clone());
                        }
                    } else if !names.contains(&name.name) {
                        names.push(name.name.clone());
                    }
                }
                // Top-level `(a, b) := rhs` bindings are module globals
                // exactly like top-level `Decl` (the checker records
                // them in `tp.bindings`; nested positions are excluded
                // there). Without this, closures/functions compiled
                // with a fresh scope cannot see destructured names.
                Stmt::Destructure { pat, .. } => {
                    destructure_names(pat, &mut names);
                }
                _ => {}
            }
        }
        names.sort();
        // Program-wide flat-array eligibility for module globals. Kept
        // conservative: any unsupported mention keeps the global boxed
        // (see `flat_global_arrays` for the contract).
        let flat_globals = crate::param_escape::flat_global_arrays(&self.tp.program, &|n| {
            self.is_unboxed_struct(n)
        });
        let mut result: Vec<(String, String, String, Option<zz_checker::Type>)> = Vec::new();
        let declared: std::collections::HashSet<String> = names.iter().cloned().collect();
        for n in names {
            let checker_ty = self.tp.bindings.get(&n).cloned();
            let flat_ctype = if flat_globals.contains(&n) {
                checker_ty.as_ref().and_then(|t| self.flat_array_c_type(t))
            } else {
                None
            };
            let ctype = match (&flat_ctype, &checker_ty) {
                // Flat global array: contiguous unboxed C buffer.
                (Some(ctype), _) => ctype.clone(),
                // Unboxed structs work for locals (conversions at every
                // use), but globals lack the store/load conversions — a
                // struct-typed global miscompiles (boxed value into an
                // unboxed decl, issue #215). Declare struct globals boxed
                // like every other composite, but KEEP the checker type:
                // field-store/read arms key struct layout off it while
                // branching raw-vs-boxed on the (boxed) C type.
                (None, Some(zz_checker::Type::Struct(name, _))) if self.is_unboxed_struct(name) => {
                    "zz_value".to_string()
                }
                (None, _) => checker_ty
                    .as_ref()
                    .map(|t| self.type_to_c(t))
                    .unwrap_or_else(|| "zz_value".to_string()),
            };
            let cid = Self::global_cid(&n);
            result.push((n.clone(), cid.clone(), ctype, checker_ty.clone()));
            // Flat arrays carry their length/capacity counters next to the
            // buffer (mirrors the local layout: `arr`, `arr_len`, `arr_cap`).
            if flat_ctype.is_some() {
                for (suffix, ctype) in [("_len", "int64_t"), ("_cap", "int64_t")] {
                    let synth_name = format!("{n}{suffix}");
                    // A user-declared global with the same spelling wins (a
                    // duplicate C definition would not compile).
                    if declared.contains(&synth_name) {
                        continue;
                    }
                    result.push((
                        synth_name.clone(),
                        format!("{cid}{suffix}"),
                        ctype.to_string(),
                        Some(zz_checker::Type::Int),
                    ));
                }
            }
        }
        result
    }

    /// Seed a NameCtx with all module-level globals.
    pub(crate) fn seed_globals(&self, names: &mut NameCtx) {
        for (zz_name, cid, ctype, checker_ty) in &self.global_list {
            names.insert_global(zz_name, cid, ctype, checker_ty.clone());
        }
    }

    /// Base C type for the pointee of a raw pointer (no trailing `*`).
    /// Nested pointers recurse through [`Lowerer::type_to_c`].
    pub(crate) fn c_abi_base(&self, ty: &zz_checker::Type) -> String {
        match ty {
            zz_checker::Type::Int => "int64_t".to_string(),
            zz_checker::Type::Float => "double".to_string(),
            zz_checker::Type::Bool => "bool".to_string(),
            zz_checker::Type::Unit | zz_checker::Type::Void => "void".to_string(),
            zz_checker::Type::Ptr { .. } => self.type_to_c(ty),
            _ => "void".to_string(),
        }
    }

    /// Get the C type name for a struct. Routes through `mangle()` so
    /// namespaced structs (e.g. `mod.Rectangle`) become a single valid
    /// C identifier (`zz_struct_mod__Rectangle`) instead of an invalid
    /// `zz_struct_mod.Rectangle`.
    pub(crate) fn struct_c_type(&self, name: &str) -> String {
        format!("zz_struct_{}", mangle(name))
    }

    /// Resolve a possibly-qualified enum name to its registered `EnumSig`.
    /// `ty_at` may return a module-qualified name (`vm_test.Shape`) while the
    /// enum table keys it either qualified or unqualified (`Shape`); match
    /// either direction so lookups always succeed.
    pub(crate) fn resolve_enum(&self, name: &str) -> Option<&zz_checker::EnumSig> {
        self.tp.enums.get(name).or_else(|| {
            self.tp
                .enums
                .iter()
                .find(|(k, _)| *k == name || name.ends_with(&format!(".{k}")))
                .map(|(_, v)| v)
        })
    }

    /// Canonical (possibly qualified) enum key for `name`. `name` may be a
    /// bare variant owner (`Shape`) or qualified (`vm_test.Shape`); returns
    /// the key as stored in `tp.enums` so that `mangle`/`enum_c_type`/
    /// `enum_tag_const` stay consistent.
    pub(crate) fn resolve_enum_key(&self, name: &str) -> Option<String> {
        self.tp
            .enums
            .keys()
            .find(|k| *k == name || name.ends_with(&format!(".{k}")))
            .cloned()
    }

    /// Is `name` a variable-mode enum (`enum Name.. { ... }`)? Variable
    /// mode lays values out as tag + the active variant's payload only
    /// (flat C struct, no heap object, no padding to the largest variant).
    /// Fixed mode (`enum Name { ... }`) keeps the boxed `ObjectValue`
    /// representation and is the default.
    pub(crate) fn is_variable_enum(&self, name: &str) -> bool {
        self.resolve_enum(name).map(|e| e.variable).unwrap_or(false)
    }

    /// C typedef name for a variable-mode enum: `zz_enum_<mangled>`.
    /// Resolves `name` to the canonical enum key so callers may pass either
    /// the bare or qualified spelling.
    pub(crate) fn enum_c_type(&self, name: &str) -> String {
        let key = self
            .resolve_enum_key(name)
            .unwrap_or_else(|| name.to_string());
        format!("zz_enum_{}", mangle(&key))
    }

    /// Tag constant name for a variant of a variable-mode enum, derived
    /// from the variant's declaration index: `ZZ_ENUM_<ENUM>_<VARIANT>`.
    /// Resolves `enum_name` to the canonical enum key so callers may pass
    /// either the bare or qualified spelling.
    pub(crate) fn enum_tag_const(&self, enum_name: &str, variant: &str) -> String {
        let key = self
            .resolve_enum_key(enum_name)
            .unwrap_or_else(|| enum_name.to_string());
        format!(
            "ZZ_ENUM_{}_{}",
            mangle(&key).to_ascii_uppercase(),
            variant.to_ascii_uppercase()
        )
    }

    /// If `ctype` is a flat array pointer (`zz_struct_X *`) produced by the
    // flat-array lowering for arrays of unboxed structs, return the struct
    /// name `X`. Returns `None` for boxed `zz_value`s and plain struct values.
    pub(crate) fn flat_array_from_ptr(&self, ctype: &str) -> Option<String> {
        ctype
            .strip_prefix("zz_struct_")?
            .strip_suffix(" *")
            // `ctype` carries the mangled identifier; callers feed the result
            // back through `struct_c_type`/`mangle`, so undo it here to avoid
            // double-escaping (`mod__X` → `mod____X`).
            .map(demangle)
    }

    /// If `ctype` is a flat scalar array pointer (`int64_t *`, `double *`,
    /// `bool *`) produced by the flat-array lowering for arrays of scalars,
    /// return the element C type string. Returns `None` for boxed `zz_value`s
    /// and non-scalar pointer types.
    pub(crate) fn scalar_array_from_ptr(&self, ctype: &str) -> Option<&str> {
        ctype.strip_suffix(" *").and_then(|inner| match inner {
            "int64_t" => Some("int64_t"),
            "double" => Some("double"),
            "bool" => Some("bool"),
            _ => None,
        })
    }

    /// Resolve the receiver of a flat-array index read `obj[k]` to
    /// `(C-id, element-ctype)`. Handles both `arr[k]` (Ident) and
    /// `ns.arr[k]` (Path for namespaced globals). Returns `None` unless
    /// the receiver is a known flat scalar array.
    ///
    /// Also checks `flat_backing`: zz_value variables backed by flat
    /// storage from list comprehensions (`[true for _ in 0..n]`).
    pub(crate) fn flat_index_receiver(
        &self,
        obj: &zz_frontend::ast::Expr,
        names: &NameCtx,
    ) -> Option<(String, String)> {
        // Flat backing from list comprehensions takes priority.
        if let zz_frontend::ast::Expr::Ident { name, .. } = obj {
            if let Some((buf_expr, elem_ctype)) = names.flat_backing.get(name) {
                return Some((buf_expr.clone(), elem_ctype.clone()));
            }
        }
        let (name, ctype) = match obj {
            zz_frontend::ast::Expr::Ident { name, .. } => {
                let ctype = names.lookup_type(name.as_str()).unwrap_or("");
                (name.clone(), ctype.to_string())
            }
            zz_frontend::ast::Expr::Path { parts, .. } if parts.len() == 2 => {
                let joined = parts.join(".");
                let ctype = names.lookup_type(&joined).unwrap_or("");
                (joined, ctype.to_string())
            }
            _ => return None,
        };
        let elem_ctype = self.scalar_array_from_ptr(&ctype)?;
        Some((name, elem_ctype.to_string()))
    }

    /// If `obj` is a flat *row* array (`a := []` of flat scalar rows, lowered
    /// to `zz_flat_row *`), return its C id and the inner row element C type.
    /// The C type check runs first, so a stale `flat_row_inner` entry from
    /// another body can never resolve a name that is not a row array here.
    pub(crate) fn flat_rows_receiver(
        &self,
        obj: &zz_frontend::ast::Expr,
        names: &NameCtx,
    ) -> Option<(String, String)> {
        let (name, ctype) = match obj {
            zz_frontend::ast::Expr::Ident { name, .. } => {
                let ctype = names.lookup_type(name.as_str()).unwrap_or("");
                (name.clone(), ctype.to_string())
            }
            zz_frontend::ast::Expr::Path { parts, .. } if parts.len() == 2 => {
                let joined = parts.join(".");
                let ctype = names.lookup_type(&joined).unwrap_or("");
                (joined, ctype.to_string())
            }
            _ => return None,
        };
        if ctype != "zz_flat_row *" {
            return None;
        }
        let inner = names.flat_row_inner.get(&name)?.clone();
        Some((name, inner))
    }

    /// Emit a raw `int64_t` index expression for flat-array indexing.
    /// Boxed-int loop variables (e.g. the `k` in `for k in 0..n`) lower to
    /// `zz_value` locals, so extract `.i`; plain int64_t locals and literals
    /// are emitted as-is.
    pub(crate) fn flat_index_expr(
        &self,
        index: &zz_frontend::ast::Expr,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let emitted = self.emit_expr(index, names, out);
        if let zz_frontend::ast::Expr::Ident { name, .. } = index {
            if names.lookup_type(name) == Some("zz_value") {
                return format!("({emitted}).i");
            }
        }
        // Literals (and other boxed scalar expressions) emit as `zz_int(3)` /
        // `zz_float(…)` / `zz_bool(…)`; a C subscript needs the raw value.
        for prefix in ["zz_int(", "zz_float(", "zz_bool("] {
            if let Some(inner) = emitted
                .strip_prefix(prefix)
                .and_then(|s| s.strip_suffix(')'))
            {
                return inner.to_string();
            }
        }
        // Boxed runtime value (e.g. function call returning int) — extract .i
        // so it can be used as a raw C array index.
        if emitted.starts_with("zz_") {
            return format!("({emitted}).i");
        }
        emitted
    }

    /// Push a flat-array read pointer binding for the current loop body.
    /// `arr[idx_name]` inside the loop emits `*ptr_name` instead of an
    /// indexed read. The binding is popped with [`pop_flat_read_ptr`].
    pub(crate) fn push_flat_read_ptr(
        &self,
        arr_cid: &str,
        ptr_name: &str,
        idx_name: &str,
        elem_ctype: &str,
    ) {
        self.flat_read_ptrs.borrow_mut().push(FlatReadPtr {
            arr_cid: arr_cid.to_string(),
            ptr_name: ptr_name.to_string(),
            idx_name: idx_name.to_string(),
            elem_ctype: elem_ctype.to_string(),
        });
    }

    /// Pop the most recently pushed flat-array read pointer binding.
    pub(crate) fn pop_flat_read_ptr(&self) {
        self.flat_read_ptrs.borrow_mut().pop();
    }

    /// Returns the pointer name for `arr[idx_name]` if an active read-pointer
    /// binding matches `(arr_cid, idx_name)`, otherwise `None`. Innermost
    /// binding wins for nested loops.
    pub(crate) fn flat_read_ptr_for(&self, arr_cid: &str, idx_name: &str) -> Option<String> {
        self.flat_read_ptrs
            .borrow()
            .iter()
            .rev()
            .find(|b| b.arr_cid == arr_cid && b.idx_name == idx_name)
            .map(|b| b.ptr_name.clone())
    }

    /// True when `e` is statically non-negative: a non-negative literal, a
    /// name tracked in [`NameCtx::nonneg`], or a sum/product/rem of
    /// non-negative operands (C's `%` keeps the left operand's sign).
    pub(crate) fn is_nonneg_expr(&self, e: &zz_frontend::ast::Expr, names: &NameCtx) -> bool {
        use zz_frontend::ast::{BinOp, Expr};
        match e {
            Expr::Int { value, .. } => *value >= 0,
            // Keyed by the C identifier, not the source name: a shadowed
            // binding gets a fresh id, so a fact can never transfer to the
            // other variable that happens to share the name.
            Expr::Ident { name, .. } => names
                .lookup(name)
                .is_some_and(|cid| names.nonneg.contains(cid)),
            Expr::Path { parts, .. } => names
                .lookup(&parts.join("."))
                .is_some_and(|cid| names.nonneg.contains(cid)),
            Expr::Binary {
                op, left, right, ..
            } => {
                matches!(op, BinOp::Add | BinOp::Mul | BinOp::Rem)
                    && self.is_nonneg_expr(left, names)
                    && self.is_nonneg_expr(right, names)
            }
            _ => false,
        }
    }

    /// Record the non-negative flow fact for a plain assignment (or a `:=`
    /// declaration) of `value` to `name`. Any value that is not provably
    /// non-negative clears the fact, so a later flat index never skips the
    /// negative-index normalization for a value that could be negative.
    /// Globals and captured locals are never tracked: a call in between can
    /// mutate them without a visible assignment at this level.
    pub(crate) fn track_nonneg_assign(
        &self,
        name: &str,
        value: &zz_frontend::ast::Expr,
        names: &mut NameCtx,
    ) {
        let trackable = !names.resolves_to_global(name) && !names.capture_set.contains(name);
        // Evaluate the RHS fact before mutating the set: `x = x + 1` reads
        // the old fact.
        let nonneg = trackable && self.is_nonneg_expr(value, names);
        names.set_nonneg_name(name, nonneg);
    }

    /// Wrap a flat index in the bounds check that matches what is statically
    /// known about it: `zz_flat_index_nn` (one unsigned compare) when the
    /// index cannot be negative, otherwise the general form that also folds
    /// negative indices.
    pub(crate) fn flat_index_checked(
        &self,
        index: &zz_frontend::ast::Expr,
        len: &str,
        func: &str,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let raw = self.flat_index_expr(index, names, out);
        self.flat_index_wrap(index, &raw, len, func, names)
    }

    /// Wrap an already-emitted raw index text in the matching flat bounds
    /// check. Use this when the index expression has side effects that must
    /// not be evaluated twice.
    pub(crate) fn flat_index_wrap(
        &self,
        index: &zz_frontend::ast::Expr,
        raw: &str,
        len: &str,
        func: &str,
        names: &NameCtx,
    ) -> String {
        let f = if self.is_nonneg_expr(index, names) {
            "zz_flat_index_nn"
        } else {
            "zz_flat_index"
        };
        format!("{f}({raw}, {len}, \"{func}\")")
    }

    /// Check if a type string is a struct type.
    pub(crate) fn is_struct_type_str(&self, type_str: &str) -> bool {
        type_str.starts_with("zz_struct_")
    }

    /// Extract the struct name from a type string like "zz_struct_Point" -> "Point".
    pub(crate) fn struct_name_from_c_type<'a>(&self, c_type: &'a str) -> Option<&'a str> {
        c_type.strip_prefix("zz_struct_")
    }

    /// Get the C type of a field from a struct type string.
    /// Returns the C type string (e.g., "int64_t", "zz_struct_Point") for the named field.
    pub(crate) fn field_type_from_struct(
        &self,
        base_c_type: &str,
        field_name: &str,
    ) -> Option<&str> {
        let mangled_suffix = self.struct_name_from_c_type(base_c_type)?;
        // The `tp.structs` keys are un-mangled (e.g. "structs.Rectangle"),
        // but the C type uses mangled names (e.g. "structs__Rectangle").
        // Find the key whose mangled form matches.
        let struct_name = self
            .tp
            .structs
            .keys()
            .find(|k| mangle(k) == mangled_suffix)?;
        let sig = self.tp.structs.get(struct_name)?;
        let (_, field_ty) = sig.fields.iter().find(|(n, _)| n == field_name)?;
        match field_ty {
            zz_checker::Type::Int => Some("int64_t"),
            zz_checker::Type::Float => Some("double"),
            zz_checker::Type::Bool => Some("bool"),
            zz_checker::Type::Struct(name, _) if self.is_unboxed_struct(name) => {
                // Return a static string — leak the Box for the 'static lifetime.
                // This is fine for codegen: small number of struct types, process exits.
                // Route through `mangle()` so a namespaced struct (e.g. `mod.Rect`)
                // produces a single valid C identifier.
                let s = format!("zz_struct_{}", mangle(name));
                Some(intern_tag(&s))
            }
            _ => None, // non-scalar boxed type: caller handles
        }
    }

    /// True when a struct field is an embedded (anonymous) field: its type
    /// is a struct whose last name segment equals the field name
    /// (`User.Base: Base`). Mirrors the checker's rule.
    pub(crate) fn is_embedded_sig_field(fname: &str, fty: &zz_checker::Type) -> bool {
        matches!(fty, zz_checker::Type::Struct(s, _) if s.rsplit('.').next().unwrap_or(s) == fname)
    }

    /// Resolve an un-mangled struct name from a C type string
    /// (`zz_struct_mod__Rect` → `mod.Rect`), or `None` for non-structs.
    pub(crate) fn unmangled_struct_name(&self, base_c_type: &str) -> Option<String> {
        let mangled_suffix = self.struct_name_from_c_type(base_c_type)?;
        self.tp
            .structs
            .keys()
            .find(|k| mangle(k) == *mangled_suffix)
            .cloned()
    }

    /// Breadth-first path of embedded field names from struct `root` to
    /// `field` (empty vec = direct field). `None` when the field is not
    /// visible on the struct at all.
    pub(crate) fn embedded_field_path(&self, root: &str, field: &str) -> Option<Vec<String>> {
        let mut visited = vec![root.to_string()];
        let mut queue: Vec<(String, Vec<String>)> = vec![(root.to_string(), Vec::new())];
        while let Some((cur, path)) = queue.first().cloned() {
            queue.remove(0);
            let sig = self.tp.structs.get(&cur)?;
            if sig.fields.iter().any(|(n, _)| n == field) {
                return Some(path);
            }
            for (fname, fty) in &sig.fields {
                if let zz_checker::Type::Struct(inner, _) = fty {
                    if Self::is_embedded_sig_field(fname, fty) && !visited.contains(inner) {
                        visited.push(inner.clone());
                        let mut next = path.clone();
                        next.push(fname.clone());
                        queue.push((inner.clone(), next));
                    }
                }
            }
        }
        None
    }

    /// Find a method promoted from an embedded struct: returns the defining
    /// struct's un-mangled name plus the embedded path to reach it. Direct
    /// methods are NOT matched here (callers check those first).
    pub(crate) fn promoted_method_target(
        &self,
        root: &str,
        method: &str,
    ) -> Option<(String, Vec<String>)> {
        let mut visited = vec![root.to_string()];
        let mut queue: Vec<(String, Vec<String>)> = vec![(root.to_string(), Vec::new())];
        while let Some((cur, path)) = queue.first().cloned() {
            queue.remove(0);
            let sig = self.tp.structs.get(&cur)?;
            for (fname, fty) in &sig.fields {
                if let zz_checker::Type::Struct(inner, _) = fty {
                    if Self::is_embedded_sig_field(fname, fty) && !visited.contains(inner) {
                        if self.reachable_funcs.contains(&format!("{inner}.{method}")) {
                            let mut found = path.clone();
                            found.push(fname.clone());
                            return Some((inner.clone(), found));
                        }
                        visited.push(inner.clone());
                        let mut next = path.clone();
                        next.push(fname.clone());
                        queue.push((inner.clone(), next));
                    }
                }
            }
        }
        None
    }

    /// C type of the leaf field reached by walking `path` (embedded field
    /// names + final field) from the struct named `root`. Used to box
    /// promoted field reads in generated C.
    pub(crate) fn promoted_leaf_ctype(&self, root: &str, path: &[String]) -> Option<String> {
        let mut cur = root.to_string();
        for (i, part) in path.iter().enumerate() {
            let sig = self.tp.structs.get(&cur)?;
            let (_, fty) = sig.fields.iter().find(|(n, _)| n == part)?;
            if i + 1 == path.len() {
                return Some(self.type_to_c(fty));
            }
            if let zz_checker::Type::Struct(inner, _) = fty {
                cur = inner.clone();
            } else {
                return None;
            }
        }
        None
    }

    /// Concrete path of a literal field: direct fields map to `[name]`,
    /// promoted (flattened) fields to their embedded prefix + `[name]`
    /// (`id` in `User{id: 1, ...}` → `[Base, id]`). Falls back to `[name]`
    /// for unknown fields (rejected by the checker; codegen never sees
    /// them in valid programs).
    pub(crate) fn literal_field_path(&self, sname: &str, fname: &str) -> Vec<String> {
        if let Some(sig) = self.tp.structs.get(sname) {
            if sig.fields.iter().any(|(n, _)| n == fname) {
                return vec![fname.to_string()];
            }
        }
        if let Some(mut prefix) = self.embedded_field_path(sname, fname) {
            if !prefix.is_empty() {
                prefix.push(fname.to_string());
                return prefix;
            }
        }
        vec![fname.to_string()]
    }
    /// the struct named `root`, expanding promoted (embedded) segments.
    /// Returns the full concrete chain (embedded hops included) plus the
    /// leaf C type for boxing.
    pub(crate) fn resolve_access_chain(
        &self,
        root: &str,
        fields: &[String],
    ) -> Option<(Vec<String>, String)> {
        let mut cur = root.to_string();
        let mut full: Vec<String> = Vec::new();
        for (fi, f) in fields.iter().enumerate() {
            let last = fi + 1 == fields.len();
            let sig = self.tp.structs.get(&cur)?;
            if sig.fields.iter().any(|(n, _)| n == f) {
                full.push(f.clone());
                if !last {
                    match sig.fields.iter().find(|(n, _)| n == f).map(|(_, t)| t) {
                        Some(zz_checker::Type::Struct(inner, _)) => cur = inner.clone(),
                        _ => return None,
                    }
                }
            } else {
                let path = self.embedded_field_path(&cur, f)?;
                if path.is_empty() {
                    return None;
                }
                for p in &path {
                    let s = self.tp.structs.get(&cur)?;
                    let (_, t) = s.fields.iter().find(|(n, _)| n == p)?;
                    full.push(p.clone());
                    match t {
                        zz_checker::Type::Struct(inner, _) => cur = inner.clone(),
                        _ => return None,
                    }
                }
                full.push(f.clone());
                if !last {
                    let s = self.tp.structs.get(&cur)?;
                    let (_, t) = s.fields.iter().find(|(n, _)| n == f)?;
                    match t {
                        zz_checker::Type::Struct(inner, _) => cur = inner.clone(),
                        _ => return None,
                    }
                }
            }
        }
        let leaf = self.promoted_leaf_ctype(root, &full)?;
        Some((full, leaf))
    }

    /// Checker struct type (un-mangled name) of a local variable, for
    /// method dispatch on boxed structs (whose C type is uniformly
    /// `zz_value`, so the C type alone cannot identify them). Checks the
    /// tracker's checker-type map, then the type checker's span map.
    pub(crate) fn checker_struct_of(
        &self,
        names: &NameCtx,
        obj_name: &str,
        obj_span: Option<zz_frontend::span::Span>,
    ) -> Option<String> {
        if let Some(zz_checker::Type::Struct(s, _)) = names.checker_types.get(obj_name) {
            return Some(s.clone());
        }
        if let Some(span) = obj_span {
            if let Some(zz_checker::Type::Struct(s, _)) = self.ty_at(names, span) {
                return Some(s.clone());
            }
        }
        None
    }

    /// Un-mangled struct name for method dispatch on a local: unboxed
    /// structs resolve through the C type (`zz_struct_X`), boxed structs
    /// (uniformly `zz_value`) through the checker's type map. `None` when
    /// the local is not a struct.
    pub(crate) fn dispatch_struct_name(
        &self,
        names: &NameCtx,
        recv_ctype: Option<&str>,
        obj_name: &str,
        obj_span: zz_frontend::span::Span,
    ) -> Option<String> {
        if let Some(recv_type) = recv_ctype {
            if let Some(mangled_name) = self.struct_name_from_c_type(recv_type) {
                // Find the un-mangled struct name (the key in `tp.structs`)
                // whose mangled C form matches `mangled_name`.
                if let Some(found) = self
                    .tp
                    .structs
                    .keys()
                    .find(|k| mangle(k) == *mangled_name)
                    .cloned()
                {
                    return Some(found);
                }
            }
        }
        self.checker_struct_of(names, obj_name, Some(obj_span))
    }

    /// Un-mangled enum name for method dispatch on a local: enum
    /// values always erase to boxed `zz_value`, so resolution goes
    /// through the checker's type map. `None` when the local is not an
    /// enum value.
    pub(crate) fn checker_enum_of(
        &self,
        names: &NameCtx,
        obj_name: &str,
        obj_span: Option<zz_frontend::span::Span>,
    ) -> Option<String> {
        if let Some(zz_checker::Type::Enum(s, _)) = names.checker_types.get(obj_name) {
            return Some(s.clone());
        }
        if let Some(span) = obj_span {
            if let Some(zz_checker::Type::Enum(s, _)) = self.ty_at(names, span) {
                return Some(s.clone());
            }
        }
        None
    }

    /// Resolve `<Enum>.<method>` for dispatch: direct hit, else the
    /// module-namespace fallback (mirrors the checker's canonical
    /// method lookup for selectively-imported enums).
    pub(crate) fn enum_method_target(&self, ename: &str, method: &str) -> Option<String> {
        let direct = format!("{ename}.{method}");
        if self.reachable_funcs.contains(&direct) || self.tp.funcs.contains_key(&direct) {
            return Some(direct);
        }
        if let Some((ns, _)) = ename.rsplit_once('.') {
            let cand = format!("{ns}.{method}");
            if self.reachable_funcs.contains(&cand) || self.tp.funcs.contains_key(&cand) {
                return Some(cand);
            }
        }
        None
    }

    /// Resolve `<Struct>.<method>` for dispatch: direct hit, else promoted
    /// from an embedded struct. Returns the impl name plus the embedded
    /// path after the receiver (empty = direct method on the struct).
    pub(crate) fn struct_method_target(
        &self,
        unmangled: &str,
        method: &str,
    ) -> Option<(String, Vec<String>)> {
        let direct = format!("{unmangled}.{method}");
        if self.reachable_funcs.contains(&direct) {
            return Some((direct, Vec::new()));
        }
        if let Some((defining, path)) = self.promoted_method_target(unmangled, method) {
            let impl_name = format!("{defining}.{method}");
            if self.reachable_funcs.contains(&impl_name) {
                return Some((impl_name, path));
            }
        }
        None
    }

    /// Typed-AST lookup scoped to the function currently being lowered.
    /// Expression spans repeat across modules (offsets restart at 0 per
    /// file), so every lookup pairs the span with the enclosing item.
    /// Unknown entries (unresolved inference) yield `None`: callers fall
    /// back to the dynamic/boxed path, which is always correct.
    pub(crate) fn ty_at(
        &self,
        names: &NameCtx,
        span: zz_frontend::span::Span,
    ) -> Option<&zz_checker::Type> {
        self.tp.type_at(&names.current_scope, span)
    }

    /// Un-mangled name of the unboxed struct an expression evaluates to,
    /// for display dispatch (`println`, f-strings, `str()`). Only
    /// Ident/Path/Field shapes lower unboxed structs to raw C values;
    /// everything else is already a `zz_value` (boxed structs flow through
    /// the C runtime, which formats them identically).
    pub(crate) fn unboxed_struct_of_expr(&self, e: &Expr, names: &NameCtx) -> Option<String> {
        match e {
            Expr::Ident { name, .. } => names
                .lookup_type(name)
                .and_then(|ct| self.unmangled_struct_name(ct)),
            Expr::Path { parts, .. } => {
                // Raw only when rooted at an unboxed local; a path rooted
                // at a boxed value (`q.x` where `q: zz_value`) lowers
                // boxed and must flow through the runtime formatter.
                let root_raw = parts
                    .first()
                    .and_then(|b| names.lookup_type(b))
                    .map(|t| t.starts_with("zz_struct_"))
                    .unwrap_or(false);
                if !root_raw {
                    return None;
                }
                match self.ty_at(names, e.span()) {
                    Some(zz_checker::Type::Struct(s, _)) if self.is_unboxed_struct(s) => {
                        Some(s.clone())
                    }
                    _ => None,
                }
            }
            Expr::Field { .. } => {
                // Same root rule as the Field lowering itself: chains
                // rooted at calls/indexes are boxed at the first step.
                let mut cur = e;
                let root_raw = loop {
                    match cur {
                        Expr::Paren { expr, .. } => cur = expr.as_ref(),
                        Expr::Field { obj: inner, .. } => cur = inner.as_ref(),
                        Expr::Path { parts, .. } => {
                            break parts
                                .first()
                                .and_then(|b| names.lookup_type(b))
                                .map(|t| t.starts_with("zz_struct_"))
                                .unwrap_or(false);
                        }
                        Expr::Ident { name: b, .. } => {
                            break names
                                .lookup_type(b)
                                .map(|t| t.starts_with("zz_struct_"))
                                .unwrap_or(false);
                        }
                        Expr::StructInit { name: s, .. } => {
                            break self.is_unboxed_struct(s);
                        }
                        _ => break false,
                    }
                };
                if !root_raw {
                    return None;
                }
                match self.ty_at(names, e.span()) {
                    Some(zz_checker::Type::Struct(s, _)) if self.is_unboxed_struct(s) => {
                        Some(s.clone())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Render an unboxed-struct-typed raw C value as a `zz_value` string via
    /// its generated `debug_string` function. The value is hoisted into a
    /// temp (prints are cold; copies keep lvalue analysis out of the
    /// picture).
    pub(crate) fn stringify_struct_value(
        &self,
        sname: &str,
        raw: String,
        names: &mut NameCtx,
        out: &mut String,
    ) -> String {
        let ctype = format!("zz_struct_{}", mangle(sname));
        let tmp = names.fresh("_dbg");
        out.push_str(&format!("    {ctype} {tmp} = {raw};\n"));
        format!("zz_struct_debug_{m}(&{tmp})", m = mangle(sname))
    }

    /// True for the display builtins that render values as strings:
    /// `println` / `print` and the `str()` cast.
    pub(crate) fn is_display_builtin(cname: &str) -> bool {
        matches!(cname, "println" | "print" | "str" | "std.str")
    }

    /// Render an unboxed-struct lvalue chain: `parts[0]` is a local whose C
    /// type is a struct, the rest are direct field names. Returns e.g.
    /// `((zaid).Base).id` — suitable for `&(...)` receiver passing.
    pub(crate) fn emit_struct_lvalue(&self, parts: &[String], names: &NameCtx) -> Option<String> {
        if parts.is_empty() {
            return None;
        }
        let base = names.lookup(&parts[0])?;
        if !self.is_struct_type_str(names.lookup_type(&parts[0])?) {
            return None;
        }
        let mut acc = format!("({base})");
        for p in &parts[1..] {
            acc = format!("({acc}).{p}");
        }
        Some(acc)
    }

    /// Auto-box a nested struct field value (e.g., r.origin.x).
    pub(crate) fn auto_box_nested_field(
        &self,
        parts: &[String],
        names: &NameCtx,
        emitted: &str,
    ) -> String {
        if parts.len() >= 2 {
            if let Some(base_type) = names.lookup_type(&parts[0]) {
                // Walk the chain: r (Rect) -> origin (Point) -> x (int)
                let mut current_type = base_type.to_string();
                for part in &parts[1..parts.len() - 1] {
                    if let Some(inner_name) = self.struct_name_from_c_type(&current_type) {
                        if let Some(sig) = self.tp.structs.get(inner_name) {
                            if let Some((_, next_ty)) = sig.fields.iter().find(|(n, _)| n == part) {
                                current_type = self.type_to_c(next_ty);
                            }
                        }
                    }
                }
                // Now current_type is the type of the second-to-last part.
                // The last part is the leaf field.
                if let Some(leaf_name) = self.struct_name_from_c_type(&current_type) {
                    if let Some(sig) = self.tp.structs.get(leaf_name) {
                        if let Some((_, leaf_ty)) =
                            sig.fields.iter().find(|(n, _)| n == parts.last().unwrap())
                        {
                            let leaf_c = self.type_to_c(leaf_ty);
                            return auto_box(emitted, Some(leaf_c.as_str()));
                        }
                    }
                }
            }
        }
        emitted.to_string()
    }

    /// Try to emit an array literal as a stack-promoted C struct:
    ///   zz_value _items_<N>[K] = { ... };
    ///   zz_array _arr_<N> = { ZZ_ARRAY_STACK_MAGIC, K, K, _items_<N> };
    ///   zz_value _v<N> = (zz_value){ZZ_ARRAY, {.arr = &_arr_<N>}};
    /// Returns Some(var_name) when stack promotion is safe (literal is
    /// non-escaping, length ≤ 8, every element is a scalar literal/ident/
    /// arithmetic op). Returns None to signal the caller to fall back to
    /// the arena-allocated path.
    ///
    /// Stack-promoted arrays carry `refs = ZZ_ARRAY_STACK_MAGIC`; the
    /// runtime recognizes this sentinel and skips `free()` paths so neither
    /// the header nor the items buffer are touched at scope exit.
    pub(crate) fn try_emit_stack_array(
        &self,
        elems: &[Expr],
        span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
    ) -> Option<String> {
        let non_esc = self.is_non_escaping(span);
        // Only promote when the array is provably non-escaping (loop-local).
        // NonEscapingOuter belongs to _func_arena (not a C stack array that
        // could dangle after its block); Escaping belongs to the heap. The
        // old `loop_arena` bypass promoted arrays regardless of
        // classification, which could dangle after a loop-arena reset.
        if !non_esc {
            return None;
        }
        // Skip empty literals — they have no items buffer to skip anyway
        // and the arena path is already O(1).
        if elems.is_empty() {
            return None;
        }
        // Cap at 8 elements: above this, the stack footprint starts to
        // hurt cache behavior and the arena path is already fast enough.
        const MAX_STACK_LEN: usize = 8;
        if elems.len() > MAX_STACK_LEN {
            return None;
        }

        // Classify each element and pre-compute its C scalar initializer.
        // Returns None if any element isn't a recognized scalar form.
        let mut inits: Vec<String> = Vec::with_capacity(elems.len());
        for e in elems {
            let init = self.emit_scalar_init(e, names, out)?;
            inits.push(init);
        }

        // Emit the three declarations.
        let counter = names.bump_counter();
        let items_var = format!("_items_{counter}");
        let arr_var = format!("_arr_{counter}");
        let v_var = format!("_v{counter}");
        let n = inits.len();
        out.push_str(&format!(
            "    zz_value {items_var}[{n}] = {{\n        {},\n    }};\n",
            inits.join(",\n        ")
        ));
        out.push_str(&format!(
            "    zz_array {arr_var} = {{ ZZ_ARRAY_STACK_MAGIC, {n}, {n}, {items_var} }};\n"
        ));
        out.push_str(&format!(
            "    zz_value {v_var} = (zz_value){{ZZ_ARRAY, {{.arr = &{arr_var}}}}};\n"
        ));
        out.push_str("    ZZ_STAT_INC(stack_promotions);\n");
        // Remember the promoted var for the binding record: the very
        // next array `:=` / `=` matches it against its emitted RHS to
        // mark the entry release-elidable (see `take_promoted_array`).
        names.last_promoted_array = Some(v_var.clone());
        Some(v_var)
    }

    /// Emit a stack-promoted dict literal: header and entries buffer both
    /// live on the C stack, released in O(1) when the frame exits. Mirrors
    /// `try_emit_stack_array`. Entries are written through `zz_dict_set`
    /// (which clones keys and moves values into the dict), so refcounting
    /// and healing match the arena/heap paths exactly. Only scalar keys and
    /// values are supported; anything else falls back to the arena/heap.
    pub(crate) fn try_emit_stack_dict(
        &self,
        entries: &[(Expr, Expr)],
        span: zz_frontend::span::Span,
        names: &mut NameCtx,
        out: &mut String,
    ) -> Option<String> {
        let non_esc = self.is_non_escaping(span);
        if !non_esc {
            return None;
        }
        // Skip empty literals — they have no entries buffer to skip anyway
        // and the arena path is already O(1).
        if entries.is_empty() {
            return None;
        }
        // Cap at 8 entries: above this, the stack footprint starts to hurt
        // cache behavior and the arena path is already fast enough.
        const MAX_STACK_LEN: usize = 8;
        if entries.len() > MAX_STACK_LEN {
            return None;
        }
        // All keys and values must be scalar forms that box to plain C
        // scalars (ints, floats, bools) or static strings. Anything else
        // (heap strings, arrays, dicts, calls) requires healing/cloning
        // beyond what the inline path can express cheaply — fall back.
        let mut boxed: Vec<(String, String)> = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            let mut kscratch = String::new();
            let mut vscratch = String::new();
            let key = self.emit_expr(k, names, &mut kscratch);
            let val = self.emit_expr(v, names, &mut vscratch);
            let kbox = box_scalar_operand(k, names, &key);
            let vbox = box_scalar_operand(v, names, &val);
            // Only accept keys/values whose boxing is a pure expression with
            // no side-effect statements (scratch must stay empty).
            if !kscratch.is_empty() || !vscratch.is_empty() {
                return None;
            }
            boxed.push((kbox, vbox));
        }

        let counter = names.bump_counter();
        let entries_var = format!("_sentries_{counter}");
        let dict_var = format!("_sdict_{counter}");
        let v_var = format!("_sv{counter}");
        let n = entries.len();
        // Zero-initialized stack entries buffer: zz_dict_set writes
        // entries[len] and bumps len, so slots past len are never read.
        out.push_str(&format!("    zz_dict_entry {entries_var}[{n}] = {{0}};\n"));
        out.push_str(&format!(
            "    zz_dict {dict_var} = {{ ZZ_DICT_STACK_MAGIC, 0, {n}, {entries_var}, NULL, 0, 0, 0 }};\n"
        ));
        for (key, val) in boxed.iter() {
            let key_tmp = names.fresh("_sdk");
            let val_tmp = names.fresh("_sdv");
            out.push_str(&format!(
                "    zz_value {key_tmp} = {key};\n    zz_value {val_tmp} = {val};\n    zz_dict_set(&{dict_var}, {key_tmp}, {val_tmp});\n    zz_release(&{key_tmp});\n    zz_release(&{val_tmp});\n"
            ));
        }
        out.push_str(&format!(
            "    zz_value {v_var} = (zz_value){{ZZ_DICT, {{.dict = &{dict_var}}}}};\n"
        ));
        out.push_str("    ZZ_STAT_INC(stack_promotions);\n");
        Some(v_var)
    }

    /// Emit a C compound literal initializer for a scalar expression.
    /// Returns `{.tag=ZZ_INT, {.i=<expr>}}` / `{.tag=ZZ_FLOAT, {.f=<expr>}}`
    /// / `{.tag=ZZ_BOOL, {.b=<expr>}}` — or None for unsupported forms.
    ///
    /// Recognized shapes:
    ///   - Int literal: `42`
    ///   - Float literal: `3.5`
    ///   - Bool literal: `true` / `false`
    ///   - Ident mapped to `int64_t`/`double`/`bool` in NameCtx
    ///   - Arithmetic Binary that already lowers to `(int64_t)(l op r)` /
    ///     `(double)(l op r)` (i.e., scalar unboxed arithmetic on locals)
    ///   - Negation of any of the above that yields a recognized scalar
    pub(crate) fn emit_scalar_init(
        &self,
        e: &Expr,
        names: &mut NameCtx,
        _out: &mut String,
    ) -> Option<String> {
        match e {
            Expr::Int { value, .. } => Some(format!("{{.tag=ZZ_INT, {{.i={value}}}}}")),
            Expr::Float { value, .. } => {
                let s = if *value == (*value).floor() && (*value).abs() < 1e15 {
                    format!("{value:.1}")
                } else {
                    format!("{value}")
                };
                Some(format!("{{.tag=ZZ_FLOAT, {{.f={s}}}}}"))
            }
            Expr::Bool { value, .. } => {
                let s = if *value { "true" } else { "false" };
                Some(format!("{{.tag=ZZ_BOOL, {{.b={s}}}}}"))
            }
            Expr::Ident { name, .. } => {
                let ty = names.lookup_type(name)?.to_string();
                let cid = names.lookup(name)?.to_string();
                match ty.as_str() {
                    "int64_t" => Some(format!("{{.tag=ZZ_INT, {{.i={cid}}}}}")),
                    "double" => Some(format!("{{.tag=ZZ_FLOAT, {{.f={cid}}}}}")),
                    "bool" => Some(format!("{{.tag=ZZ_BOOL, {{.b={cid}}}}}")),
                    _ => None,
                }
            }
            Expr::Unary { op, expr, .. } => {
                match op {
                    zz_frontend::ast::UnOp::Neg => {
                        // `-x` keeps the inner scalar's tag: negating a float
                        // must stay a float (`[-0.5]` used to become an
                        // `Int 0` when the payload was written through `.i`).
                        let inner = self.emit_scalar_init(expr, names, _out)?;
                        if let Some(rest) = inner.strip_prefix("{.tag=ZZ_INT, {.i=") {
                            let v = rest.strip_suffix("}}").unwrap_or(rest);
                            Some(format!("{{.tag=ZZ_INT, {{.i=-({v})}}}}"))
                        } else if let Some(rest) = inner.strip_prefix("{.tag=ZZ_FLOAT, {.f=") {
                            let v = rest.strip_suffix("}}").unwrap_or(rest);
                            Some(format!("{{.tag=ZZ_FLOAT, {{.f=-({v})}}}}"))
                        } else {
                            // Not a numeric scalar (e.g. a bool): let the
                            // generic `zz_neg` path handle it.
                            None
                        }
                    }
                    zz_frontend::ast::UnOp::Pos => self.emit_scalar_init(expr, names, _out),
                    zz_frontend::ast::UnOp::Not => {
                        let inner_b = self.emit_scalar_bool_init(expr, names)?;
                        Some(format!("{{.tag=ZZ_BOOL, {{.b=!({inner_b})}}}}"))
                    }
                    zz_frontend::ast::UnOp::BitNot => {
                        // Bitwise not is an integer operation; a float
                        // operand is a checker error, so int-only here.
                        let inner = self.emit_scalar_init(expr, names, _out)?;
                        let stripped = inner.strip_prefix("{.tag=ZZ_INT, {.i=")?;
                        let stripped = stripped.strip_suffix("}}").unwrap_or(stripped);
                        Some(format!("{{.tag=ZZ_INT, {{.i=~({stripped})}}}}"))
                    }
                }
            }
            Expr::Paren { expr, .. } => self.emit_scalar_init(expr, names, _out),
            Expr::Binary { .. } => {
                // Binary ops only lower to a raw scalar C expression when
                // both operands are scalar locals. Emit via the regular
                // path and inspect the leading cast. Use a scratch buffer
                // so we don't pollute the caller's C output.
                let mut scratch = String::new();
                let emitted = self.emit_expr(e, names, &mut scratch);
                if emitted.starts_with("(int64_t)(") {
                    let inner = &emitted[10..emitted.len() - 1];
                    return Some(format!("{{.tag=ZZ_INT, {{.i={inner}}}}}"));
                }
                if emitted.starts_with("(double)(") {
                    let inner = &emitted[9..emitted.len() - 1];
                    return Some(format!("{{.tag=ZZ_FLOAT, {{.f={inner}}}}}"));
                }
                if emitted.starts_with("(bool)(") {
                    let inner = &emitted[7..emitted.len() - 1];
                    return Some(format!("{{.tag=ZZ_BOOL, {{.b={inner}}}}}"));
                }
                None
            }
            _ => None,
        }
    }

    /// Like `emit_scalar_init`, but forces a boolean-typed inner expression
    /// (used for `!x` where x is a bool ident/literal).
    pub(crate) fn emit_scalar_bool_init(&self, e: &Expr, names: &NameCtx) -> Option<String> {
        match e {
            Expr::Bool { value, .. } => {
                let s = if *value { "true" } else { "false" };
                Some(s.to_string())
            }
            Expr::Ident { name, .. } => {
                let ty = names.lookup_type(name)?;
                if ty == "bool" {
                    return names.lookup(name).map(|cid| cid.to_string());
                }
                None
            }
            _ => None,
        }
    }
}

/// True if an emitted C expression is already a raw scalar (not a boxed
/// `zz_value` needing `.{i,f,b}` extraction): an explicit scalar cast, or
/// a bare variable whose known C type is scalar. `ident` is the ZZ source
/// name when the expression is a plain variable (C ids differ from ZZ
/// names, so the emitted string alone cannot be looked up). Without this
/// check, scalar-to-scalar copies (`s := sx`, `s = sy` between raw
/// locals) miscompile to `(v).f` on a plain `double`.
pub(crate) fn emitted_is_raw_scalar(emitted: &str, names: &NameCtx, ident: Option<&str>) -> bool {
    if emitted.starts_with("(int64_t)(")
        || emitted.starts_with("(double)(")
        || emitted.starts_with("(bool)(")
    {
        return true;
    }
    // Bare scalar globals emit raw (`zz_global_*` for int64_t / double /
    // bool globals) with no cast prefix — and callers don't always pass
    // the source ident (function-body values may arrive wrapped), so
    // match the emitted C id against the globals table directly.
    if names.globals.values().any(|(gid, gtype)| {
        emitted == *gid && matches!(gtype.as_str(), "int64_t" | "double" | "bool")
    }) {
        return true;
    }
    let mut candidates = Vec::new();
    if let Some(name) = ident {
        candidates.push(name);
    }
    if !emitted.is_empty()
        && emitted
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        candidates.push(emitted);
    }
    candidates.into_iter().any(|key| {
        matches!(
            names.lookup_type(key),
            Some("int64_t") | Some("double") | Some("bool")
        )
    })
}

/// Auto-box an unboxed scalar expression to a `zz_value` C expression.
/// If the expression is already a `zz_value` (i.e., the variable's C type is
/// `zz_value` or unknown), it is returned as-is. Otherwise, the appropriate
/// boxing helper (`zz_int`, `zz_float`, `zz_bool`) is inserted.
pub(crate) fn auto_box(expr: &str, ctype: Option<&str>) -> String {
    // Idempotency guard: if the expression is already a boxed zz_value
    // (e.g. from emit_expr boxing struct field access), do NOT re-wrap.
    if expr.starts_with("zz_int(")
        || expr.starts_with("zz_float(")
        || expr.starts_with("zz_bool(")
        || expr.starts_with("zz_clone(")
        || expr.starts_with("zz_unit()")
        || expr.starts_with("zz_object_get_field(")
    {
        return expr.to_string();
    }
    match ctype {
        Some("int64_t") => format!("zz_int({expr})"),
        Some("double") => format!("zz_float({expr})"),
        Some("bool") => format!("zz_bool({expr})"),
        _ => expr.to_string(),
    }
}

/// C scalar type of a raw (unboxed) local by its emitted C identifier.
fn raw_local_ctype(emitted: &str, names: &NameCtx) -> Option<&'static str> {
    for entries in names.stack.values() {
        if let Some((cid, ctype)) = entries.last() {
            if cid == emitted {
                return match ctype.as_str() {
                    "int64_t" => Some("int64_t"),
                    "double" => Some("double"),
                    "bool" => Some("bool"),
                    _ => None,
                };
            }
        }
    }
    for (cid, ctype) in names.globals.values() {
        if cid == emitted {
            return match ctype.as_str() {
                "int64_t" => Some("int64_t"),
                "double" => Some("double"),
                "bool" => Some("bool"),
                _ => None,
            };
        }
    }
    for (cid, ctype) in names.cap_deref.values() {
        if cid == emitted {
            return match ctype.as_str() {
                "int64_t" => Some("int64_t"),
                "double" => Some("double"),
                "bool" => Some("bool"),
                _ => None,
            };
        }
    }
    None
}

/// C return type of a scalar-specialized call by its emitted symbol text
/// (`zz_fn_<mangled>_u(...)` or a monomorphized `zz_fn_<mangled>_T_<types>(...)`).
fn raw_call_ctype(emitted: &str, names: &NameCtx) -> Option<&'static str> {
    // `emit_expr` may wrap a call in parens; the call itself starts at the
    // first `zz_fn_`.
    let start = emitted.find("zz_fn_")?;
    let callee = emitted[start..].strip_prefix("zz_fn_")?.split('(').next()?;
    if start > 0 && !emitted[..start].chars().all(|c| c == '(') {
        return None;
    }
    for (name, (ret, _arity, is_generic, _mask)) in names.scalar_fn_sigs.iter() {
        let mangled = mangle(name);
        let hit = if *is_generic {
            callee.starts_with(&format!("{mangled}_T_"))
        } else {
            callee == format!("{mangled}_u")
        };
        if hit {
            return Some(ret);
        }
    }
    None
}

/// True when an already-emitted expression is a raw C scalar (cast marker,
/// raw local/global, or scalar-specialized call) rather than a `zz_value`.
pub(crate) fn emitted_is_raw_c_scalar(emitted: &str, names: &NameCtx) -> bool {
    emitted.starts_with("(int64_t)(")
        || emitted.starts_with("(double)(")
        || emitted.starts_with("(bool)(")
        || raw_local_ctype(emitted, names).is_some()
        || raw_call_ctype(emitted, names).is_some()
}

/// Box an already-emitted value for storage in a `zz_value` slot. Raw C
/// scalar emissions get the matching `zz_value` constructor; emissions that
/// already are `zz_value` pass through unchanged. `ctype` is the static C
/// scalar type of the expression when known.
pub(crate) fn box_emitted_scalar(emitted: &str, ctype: Option<&str>, names: &NameCtx) -> String {
    let ctor = match ctype {
        Some("int64_t") => "zz_int",
        Some("double") => "zz_float",
        Some("bool") => "zz_bool",
        _ => return emitted.to_string(),
    };
    if emitted_is_raw_c_scalar(emitted, names) {
        format!("{ctor}({emitted})")
    } else {
        emitted.to_string()
    }
}

/// True if an expression can be duplicated in generated C without
/// changing program semantics (no side effects, no captured temporaries).
/// Used by pow strength reduction (`x ** 2` → `x * x`), which emits the
/// base expression twice.
pub(crate) fn is_dup_safe(e: &Expr) -> bool {
    match e {
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Bool { .. }
        | Expr::Str { .. }
        | Expr::Ident { .. }
        | Expr::Path { .. } => true,
        Expr::Paren { expr, .. } => is_dup_safe(expr),
        _ => false,
    }
}

/// Map a binary operator to its `zz_binop` runtime opcode (`ZZOP_*`
/// in `runtime/core.h`). Shared by the expression Binary lowering and
/// compound assignment on index/field targets, which always route
/// through the boxed path.
pub(crate) fn binop_runtime_op(op: &zz_frontend::ast::BinOp) -> &'static str {
    use zz_frontend::ast::BinOp;
    match op {
        BinOp::Add => "ZZOP_ADD",
        BinOp::Sub => "ZZOP_SUB",
        BinOp::Mul => "ZZOP_MUL",
        BinOp::Div => "ZZOP_DIV",
        BinOp::Rem => "ZZOP_REM",
        BinOp::Pow => "ZZOP_POW",
        BinOp::Eq => "ZZOP_EQ",
        BinOp::Ne => "ZZOP_NE",
        BinOp::Lt => "ZZOP_LT",
        BinOp::Gt => "ZZOP_GT",
        BinOp::Le => "ZZOP_LE",
        BinOp::Ge => "ZZOP_GE",
        BinOp::BitAnd => "ZZOP_AND",
        BinOp::BitOr => "ZZOP_OR",
        BinOp::BitXor => "ZZOP_XOR",
        BinOp::Shl => "ZZOP_SHL",
        BinOp::Shr => "ZZOP_SHR",
        _ => "ZZOP_ADD",
    }
}

/// True when an array-literal element is safe to re-execute at each
/// forwarded read: no calls, no indexing, and no division/remainder
/// except by a statically-nonzero literal divisor. Forwarding a
/// trapping `x / y` would move the trap from construction (always
/// executed) to the read (possibly dead or conditional) — a behavior
/// change in crashing programs. Everything else here is total.
pub(crate) fn elem_is_total(e: &Expr) -> bool {
    match e {
        Expr::Int { .. } | Expr::Float { .. } | Expr::Bool { .. } | Expr::Str { .. } => true,
        Expr::Ident { .. } | Expr::Path { .. } => true,
        Expr::Paren { expr, .. } => elem_is_total(expr),
        Expr::Unary { expr, .. } => elem_is_total(expr),
        Expr::Binary {
            op, left, right, ..
        } => {
            use zz_frontend::ast::BinOp::{Div, Rem};
            if matches!(op, Div | Rem) && !is_nonzero_lit(right) {
                return false;
            }
            elem_is_total(left) && elem_is_total(right)
        }
        Expr::Index { obj, index, .. } => elem_is_total(obj) && elem_is_total(index),
        _ => false,
    }
}

/// True for a literal divisor that cannot trap: nonzero int, or finite
/// nonzero float.
fn is_nonzero_lit(e: &Expr) -> bool {
    match e {
        Expr::Int { value, .. } => *value != 0,
        Expr::Float { value, .. } => *value != 0.0 && value.is_finite(),
        Expr::Paren { expr, .. } => is_nonzero_lit(expr),
        _ => false,
    }
}

/// Classify a binary operand as a recognized scalar shape, returning its C
/// type (`"int64_t"` / `"double"`) if so. Recognized shapes:
///   - Int literal  → `"int64_t"`
///   - Float literal (whole-number form, like `1.0` / `2.5`) → `"double"`
///   - Ident mapped to `int64_t`/`double`/`bool` in NameCtx
///   - Path (e.g. `main.x` global) mapped to scalar in NameCtx
///   - Negation of any of the above
///
///   Used by the Binary emit path to detect when both sides are scalar and
///   emit raw `lhs <op> rhs` instead of routing through the boxed `zz_binop`.
pub(crate) fn scalar_operand_type(e: &Expr, names: &NameCtx) -> Option<&'static str> {
    match e {
        Expr::Int { .. } => Some("int64_t"),
        Expr::Float { value, .. } => {
            if value.is_finite() {
                Some("double")
            } else {
                None
            }
        }
        Expr::Ident { name, .. } => match names.lookup_type(name)? {
            "int64_t" => Some("int64_t"),
            "double" => Some("double"),
            "bool" => Some("bool"),
            _ => None,
        },
        Expr::Path { parts, .. } => {
            // Globals lower as `ns.name`; struct field access (p.x) is not scalar.
            // Only treat as scalar when the joined name resolves to a scalar global
            // and it is NOT a struct-typed base (field access handled elsewhere).
            let joined = parts.join(".");
            // If base resolves to a struct type, this is field access, not a scalar var.
            if parts.len() == 2 {
                if let Some(base_ty) = names.lookup_type(&parts[0]) {
                    if base_ty.starts_with("zz_struct_") {
                        return None;
                    }
                }
            }
            match names.lookup_type(&joined)? {
                "int64_t" => Some("int64_t"),
                "double" => Some("double"),
                "bool" => Some("bool"),
                _ => None,
            }
        }
        Expr::Field { obj, .. } => {
            // Raw struct field read on an unboxed local (`p.x` where `p` is a
            // `zz_struct_*` raw C value). Scalar fields lower to raw C
            // arithmetic; the Binary handler's `field_read_scalar` override
            // refines the exact field type at emission time. Returns int64_t
            // conservatively — correct for int fields (the common case).
            if let Expr::Ident { name: obj_name, .. } = obj.as_ref() {
                let ctype = names.lookup_type(obj_name).unwrap_or("");
                if ctype.starts_with("zz_struct_") {
                    return Some("int64_t");
                }
            }
            None
        }
        Expr::Unary { op, expr, .. } => {
            let inner = scalar_operand_type(expr, names)?;
            match op {
                zz_frontend::ast::UnOp::Neg => Some(inner),
                zz_frontend::ast::UnOp::Pos => Some(inner),
                zz_frontend::ast::UnOp::Not => Some("bool"),
                zz_frontend::ast::UnOp::BitNot => {
                    if inner == "int64_t" {
                        Some("int64_t")
                    } else {
                        None
                    }
                }
            }
        }
        Expr::Paren { expr, .. } => scalar_operand_type(expr, names),
        Expr::Call { callee, args, .. } => {
            // Calls to scalar-specialized user functions yield raw C scalars.
            // Only direct `Ident` callees: shadowing locals hold closure values
            // (indirect dispatch), and Path/method callees keep the boxed path.
            // Arity must match exactly (specialized functions take no defaults).
            let callee_name: String = match callee.as_ref() {
                Expr::Ident { name, .. } => name.to_string(),
                Expr::Path { parts, .. } => parts.join("."),
                _ => return None,
            };
            let name = callee_name.as_str();
            if names.lookup(name).is_none() {
                if let Some(&(ret, arity, _, _)) = names.scalar_fn_sigs.get(name) {
                    if arity == args.len() {
                        return Some(ret);
                    }
                }
            }
            None
        }
        Expr::Binary {
            op, left, right, ..
        } => {
            // `int(X) ?? d` / `float(X) ?? d` with scalar X: the casts
            // never fail on scalars, so the whole Elvis is the unwrapped
            // conversion — a raw int64_t / double. Must stay in lockstep
            // with the scalar_operand_c Elvis folds that lower these to
            // raw C; without this arm the parent binop's scalar gate
            // rejects the node and those folds never fire.
            if matches!(op, zz_frontend::ast::BinOp::Elvis) {
                let Expr::Call { callee, args, .. } = left.as_ref() else {
                    return None;
                };
                let Expr::Ident { name, .. } = callee.as_ref() else {
                    return None;
                };
                if args.len() != 1 {
                    return None;
                }
                let arg_t = scalar_operand_type(&args[0], names)?;
                return match (name.as_str(), arg_t) {
                    ("int" | "std.int", "int64_t" | "double") => Some("int64_t"),
                    ("float" | "std.float", "int64_t" | "double") => Some("double"),
                    _ => None,
                };
            }
            // Binary ops on scalar operands stay scalar, so arithmetic in
            // generic call args (e.g. `math.exp(x * 0.5)`) classifies as
            // raw C scalar and can be passed to `_u`/monomorphized functions
            // without boxing.
            let lt = scalar_operand_type(left, names)?;
            let rt = scalar_operand_type(right, names)?;
            match op {
                zz_frontend::ast::BinOp::Add
                | zz_frontend::ast::BinOp::Sub
                | zz_frontend::ast::BinOp::Mul
                | zz_frontend::ast::BinOp::Div
                | zz_frontend::ast::BinOp::Rem
                | zz_frontend::ast::BinOp::BitAnd
                | zz_frontend::ast::BinOp::BitOr
                | zz_frontend::ast::BinOp::BitXor => match (lt, rt) {
                    ("int64_t", "int64_t") => Some("int64_t"),
                    ("double", "double") => Some("double"),
                    ("double", "int64_t") | ("int64_t", "double") => Some("double"),
                    _ => None,
                },
                zz_frontend::ast::BinOp::Lt
                | zz_frontend::ast::BinOp::Le
                | zz_frontend::ast::BinOp::Gt
                | zz_frontend::ast::BinOp::Ge
                | zz_frontend::ast::BinOp::Eq
                | zz_frontend::ast::BinOp::Ne => Some("bool"),
                _ => None,
            }
        }
        Expr::Index { obj, index, .. } => {
            // Stack-array element forwarding (SROA): `arr[lit]` where
            // `arr` is bound to a pure-scalar literal in straight-line
            // code classifies as the element's scalar type, so
            // arithmetic over it stays raw end to end. Dynamic indices
            // and non-recorded bases keep the boxed `zz_index_get` path.
            let Expr::Ident { name, .. } = obj.as_ref() else {
                return None;
            };
            let Expr::Int { value, .. } = index.as_ref() else {
                return None;
            };
            let (_, t) = names.stack_array_elem(name, *value)?;
            Some(t)
        }
        _ => None,
    }
}

/// Remove whitespace and redundant outer parentheses for symbolic text
/// comparison of C scalar expressions.
fn strip_ws_parens(s: &str) -> String {
    let mut t: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    loop {
        if t.len() >= 2 && t.starts_with('(') && t.ends_with(')') {
            let inner = &t[1..t.len() - 1];
            let mut depth = 0i32;
            let mut balanced = true;
            for c in inner.chars() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth < 0 {
                            balanced = false;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if balanced && depth == 0 {
                t = inner.to_string();
                continue;
            }
        }
        break;
    }
    t
}

/// Normalize a simple C product into a sorted factor list so commutative
/// forms compare equal (`n * n` vs `v0 * v0`, `n * 4` vs `4 * n`).
fn normalize_product(s: &str) -> Vec<String> {
    let t = strip_ws_parens(s);
    let mut factors = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in t.chars() {
        match c {
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth -= 1;
                cur.push(c);
            }
            '*' if depth == 0 => factors.push(std::mem::take(&mut cur)),
            _ => cur.push(c),
        }
    }
    factors.push(cur);
    for f in &mut factors {
        *f = f.trim_matches(|c| c == '(' || c == ')').to_string();
    }
    factors.sort();
    factors
}

/// Prove that a flat-array index of the form `A * L + R` (or `A * L`,
/// `R + A * L`) is in bounds when the array length is `bound_A * L`:
/// `A < bound_A` (loop bound) and `R < L` (loop bound), so
/// `A*L + R <= (bound_A-1)*L + (L-1) = bound_A*L - 1 < length`.
///
/// This covers the matrix-kernel shape `a[i * n + k]` / `c[i * n + j]`
/// where the buffer was sized `n * n` by a comprehension and both `i`
/// and `k` are bounded by `n`. Sound because the symbols are unique C
/// identifiers (equal text ⟹ same runtime variable).
pub(crate) fn flat_arith_index_in_bounds(index: &Expr, arr_name: &str, names: &NameCtx) -> bool {
    let Some(len_text) = names.array_len_exprs.get(arr_name) else {
        return false;
    };
    let (a, l, r): (&Expr, &Expr, Option<&Expr>) = match index {
        Expr::Binary {
            op: zz_frontend::ast::BinOp::Add,
            left,
            right,
            ..
        } => match (left.as_ref(), right.as_ref()) {
            (
                Expr::Binary {
                    op: zz_frontend::ast::BinOp::Mul,
                    left: a,
                    right: l,
                    ..
                },
                r,
            ) => (a, l, Some(r)),
            (
                r,
                Expr::Binary {
                    op: zz_frontend::ast::BinOp::Mul,
                    left: a,
                    right: l,
                    ..
                },
            ) => (a, l, Some(r)),
            _ => return false,
        },
        Expr::Binary {
            op: zz_frontend::ast::BinOp::Mul,
            left: a,
            right: l,
            ..
        } => (a, l, None),
        _ => return false,
    };
    let Expr::Ident { name: a_name, .. } = a else {
        return false;
    };
    let Some(bound_a) = names.loop_bounds.get(a_name) else {
        return false;
    };
    let sym_l = match l {
        Expr::Ident { name, .. } => match names.lookup(name) {
            Some(s) => s.to_string(),
            None => return false,
        },
        Expr::Int { value, .. } => value.to_string(),
        _ => return false,
    };
    if let Some(r) = r {
        match r {
            Expr::Int { value: 0, .. } => {}
            Expr::Ident { name: r_name, .. } => {
                let Some(bound_r) = names.loop_bounds.get(r_name) else {
                    return false;
                };
                if strip_ws_parens(bound_r) != strip_ws_parens(&sym_l) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    normalize_product(&format!("{bound_a} * {sym_l}")) == normalize_product(len_text)
}

/// Raw C text plus C scalar type for an already-lowered expression, or
/// `None` when the emission is boxed (or of unknown shape).
///
/// Sources, in order:
/// 1. `scalar_operand_c` — classifier-derived raw text (literals, scalar
///    locals, negation, folds). Trusted as-is, mirroring historical use.
/// 2. Cast markers (`(int64_t)(…)` …) on the emitted text — produced by
///    raw binary folds and unboxed `_u` calls. The marker encodes the type.
///
/// A scalar-typed expression whose emission is NEITHER (e.g. a
/// specialized call that fell back to the boxed convention) yields
/// `None`: callers must not wrap it again (that double-boxes) and must
/// not feed it to raw C operators (that miscompiles). This agreement —
/// classify scalar ⟺ emit raw — is what keeps the unboxed paths sound.
pub(crate) fn raw_scalar_text(
    e: &Expr,
    emitted: &str,
    names: &NameCtx,
) -> Option<(String, &'static str)> {
    // Recognize `len(var)` as a raw int64_t constant when `var` was bound
    // to an array/dict literal of known length. This lets `sum + len(arr)`
    // lower to raw C arithmetic instead of boxed zz_binop calls.
    if let Expr::Call { callee, args, .. } = e {
        if let Expr::Ident {
            name: callee_name, ..
        } = callee.as_ref()
        {
            if callee_name == "len" && args.len() == 1 {
                if let Expr::Ident { name: arg_name, .. } = &args[0] {
                    if let Some(n) = names.array_len(arg_name) {
                        return Some((n.to_string(), "int64_t"));
                    }
                    if let Some(n) = names.dict_len(arg_name) {
                        return Some((n.to_string(), "int64_t"));
                    }
                }
            }
            // Also recognize `zz_int(N)` as a raw int64_t constant.
            if callee_name == "zz_int" && args.len() == 1 {
                if let Expr::Int { value, .. } = &args[0] {
                    return Some((value.to_string(), "int64_t"));
                }
            }
        }
    }
    // Constant-folded emission (`zz_int(14)` from `fold_constant_expr`):
    // the emitted literal is authoritative for the foldable expression
    // kinds. Re-deriving raw C from the AST below would discard the fold
    // (`zz_int(14)` → `zz_int((2 + (3 * 4)))`), so unbox the literal and
    // let the caller re-wrap it.
    if matches!(
        e,
        Expr::Binary { .. } | Expr::Unary { .. } | Expr::Paren { .. }
    ) {
        for (ctor, t) in [
            ("zz_int(", "int64_t"),
            ("zz_float(", "double"),
            ("zz_bool(", "bool"),
        ] {
            if let Some(inner) = emitted.strip_prefix(ctor).and_then(|s| s.strip_suffix(')')) {
                if !inner.is_empty() {
                    return Some((inner.to_string(), t));
                }
            }
        }
    }
    if let (Some(raw), Some(t)) = (scalar_operand_c(e, names), scalar_operand_type(e, names)) {
        return Some((raw, t));
    }
    // Handle `Expr::Field` reads on unboxed struct locals — both direct
    // (`p.field`) and chained (`a.b.c.field`) where the chain root is a
    // raw C struct (type starts with "zz_struct_"). The emitted text is
    // already raw C, but scalar_operand_c/type lack a Field arm, so
    // classify it here by walking the chain to the root Ident.
    if let Expr::Field { obj, .. } = e {
        let root_name = field_chain_root(obj);
        if let Some(root_name) = root_name {
            let ctype = names.lookup_type(root_name).unwrap_or("");
            if ctype.starts_with("zz_struct_") {
                return Some((emitted.to_string(), "int64_t"));
            }
        }
    }
    // Flat scalar array reads: the Index lowering boxes int/float reads
    // (`zz_int((arr)[i])`) but leaves bool reads as a raw C `bool` so `if`
    // / `while` conditions can test them directly. Classify only the raw
    // (bool) form here; the boxed int/float forms pass through untouched so
    // value contexts never double-box.
    if let Expr::Index { obj, .. } = e {
        if let Expr::Ident { name, .. } = obj.as_ref() {
            if names.lookup_type(name) == Some("bool *")
                && !emitted.starts_with("zz_bool(")
                && !emitted.starts_with("zz_int(")
                && !emitted.starts_with("zz_float(")
            {
                return Some((emitted.to_string(), "bool"));
            }
        }
    }
    let ident = match e {
        Expr::Ident { name, .. } => {
            // Return the raw C identifier only when the local is a raw scalar
            // (C type int64_t/double/bool, not boxed zz_value). Boxed locals
            // must go through the boxed path — returning the emitted zz_value
            // expression here would cause _u functions to receive zz_value
            // args instead of raw scalars.
            if let Some((cid, ctype)) = names.stack.get(name).and_then(|v| v.last()) {
                match ctype.as_str() {
                    "int64_t" => return Some((cid.to_string(), "int64_t")),
                    "double" => return Some((cid.to_string(), "double")),
                    "bool" => return Some((cid.to_string(), "bool")),
                    _ => return None,
                }
            }
            None
        }
        Expr::Call { callee, args, .. } => {
            let callee_name: String = match callee.as_ref() {
                Expr::Ident { name, .. } => name.to_string(),
                Expr::Path { parts, .. } => parts.join("."),
                _ => return None,
            };
            let &(ret_str, arity, is_generic, _) =
                names.scalar_fn_sigs.get(callee_name.as_str())?;
            if names.lookup(callee_name.as_str()).is_some() || args.len() != arity {
                return None;
            }
            // The emitted text is authoritative: a scalar-specialized call
            // that emitted raw (`_u` / monomorphized form) is exactly the
            // raw text callers need, with no name reconstruction.
            if emitted_is_raw_c_scalar(emitted, names) {
                return Some((emitted.to_string(), ret_str));
            }
            if is_generic {
                // Generic calls only emit raw through the monomorphized
                // path; a boxed emission means the raw variant is unknown.
                return None;
            }
            // If `try_emit_math_native_raw` already emitted a libm call
            // (`(double)(sqrt(x))`, `(int64_t)(floor(x))`, etc.) and
            // `emit_call` wrapped it in `zz_float((double)(...))`,
            // strip that wrapper and return the raw scalar text. The
            // caller will re-wrap with the appropriate `zz_*` constructor.
            // Only strip for known libm functions to avoid replacing
            // non-libm `zz_float(...)` wrappers (e.g. pure-ZZ stdlib calls
            // that happen to be boxed as zz_float).
            let stripped = emitted
                .strip_prefix("zz_float(")
                .or_else(|| emitted.strip_prefix("zz_int("))
                .or_else(|| emitted.strip_prefix("zz_bool("))
                .and_then(|s| s.strip_suffix(')'));
            if let Some(inner) = stripped {
                let libm_funcs = [
                    "sin", "cos", "tan", "asin", "acos", "atan", "log", "log10", "exp", "sqrt",
                    "floor", "ceil",
                ];
                if libm_funcs.iter().any(|f| inner.contains(&format!("({f}("))) {
                    return Some((inner.to_string(), ret_str));
                }
            }
            // Non-generic call emitted boxed (outside `_u` bodies): the
            // `_u` variant is still valid raw C text for raw contexts.
            let mangled = mangle(&callee_name);
            let mut raws: Vec<String> = Vec::with_capacity(args.len());
            for arg in args.iter() {
                raws.push(scalar_operand_c(arg, names)?);
            }
            return Some((format!("zz_fn_{}_u({})", mangled, raws.join(", ")), ret_str));
        }
        Expr::Path { parts, .. } => {
            let joined = parts.join(".");
            names
                .checker_types
                .get(&joined)
                .map(|_| parts.join(".").to_string())
        }
        _ => None,
    };
    if emitted_is_raw_scalar(emitted, names, ident.as_deref()) {
        let t = if emitted.starts_with("(double)(") {
            "double"
        } else if emitted.starts_with("(bool)(") {
            "bool"
        } else {
            "int64_t"
        };
        // Unbox a `zz_int(raw)`/`zz_float(raw)`/`zz_bool(raw)` emission
        // produced by `auto_box` so callers (e.g. the scalar-specialized
        // `_u` fast path, which needs a true raw `int64_t`/`double`/`bool`
        // argument) receive the real scalar instead of a boxed `zz_value`.
        // Cast-form emissions like `(int64_t)(2 * 3)` are already raw and
        // pass through unchanged.
        let raw = emitted
            .strip_prefix("zz_int(")
            .and_then(|s| s.strip_suffix(')'))
            .or_else(|| {
                emitted
                    .strip_prefix("zz_float(")
                    .and_then(|s| s.strip_suffix(')'))
            })
            .or_else(|| {
                emitted
                    .strip_prefix("zz_bool(")
                    .and_then(|s| s.strip_suffix(')'))
            })
            .unwrap_or(emitted);
        return Some((raw.to_string(), t));
    }
    None
}

/// Walk a field/paren chain down to its root `Ident`, returning the root's
/// name. Used by `raw_scalar_text` to classify chained field reads
/// (`a.b.c.field`) on unboxed struct locals as raw scalars.
fn field_chain_root(e: &Expr) -> Option<&str> {
    match e {
        Expr::Ident { name, .. } => Some(name),
        Expr::Field { obj, .. } => field_chain_root(obj),
        Expr::Paren { expr, .. } => field_chain_root(expr),
        _ => None,
    }
}

/// Return the unboxed C scalar expression for a binary operand. Used
/// after `scalar_operand_type` returns Some to build a raw C arithmetic
/// expression without going through `zz_binop`.
/// Wrap a binary operand — classified as a scalar by `scalar_operand_type`
/// OR emitted as a raw C cast — into its boxed `zz_value` form for the
/// `zz_binop` path. Uses the raw unboxed expression from
/// `scalar_operand_c` (literal body, raw C variable, ...) instead of the
/// already-emitted expression, so literals that emit as `zz_int(1)` never
/// end up double-boxed as `zz_int(zz_int(1))`. Nested binary operands that
/// lower to a raw C cast like `(int64_t)(2 * 3)` are recognized through the
/// cast marker and boxed with the matching constructor.
///
/// `field_hint` optionally provides the C type of a struct field access
/// expression (e.g. `"int64_t"`, `"double"`) when the caller already
/// resolved it from the type system. This avoids the free function needing
/// access to the Lowerer's struct registry.
pub(crate) fn is_simple_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_') && !s.starts_with("zz_")
}

pub(crate) fn box_scalar_operand(e: &Expr, names: &NameCtx, emitted: &str) -> String {
    // `raw_scalar_text` (not bare classification): a scalar-typed
    // expression whose emission is already boxed — e.g. a specialized
    // call that fell back to the boxed convention — must pass through.
    // Wrapping it again double-boxes (`zz_int(zz_fn_…(…))`).
    let result = match raw_scalar_text(e, emitted, names) {
        Some((raw, "double")) => format!("zz_float({raw})"),
        Some((raw, "bool")) => format!("zz_bool({raw})"),
        Some((raw, _)) => format!("zz_int({raw})"),
        None => raw_fallback_box(e, names, emitted),
    };
    result
}

/// Legacy fallbacks for expressions the classifier does not recognize:
/// cast markers, then C-identifier scope scans. Split out of
/// `box_scalar_operand` so the classified arms above stay a pure
/// `raw_scalar_text` decision.
pub(crate) fn raw_fallback_box(e: &Expr, names: &NameCtx, emitted: &str) -> String {
    // Box a bare string `Ident` (e.g. a local passed as `v0`) so that
    // `zz_binop_cat`/native callees don't `zz_release` the live local's
    // buffer and leave it dangling when the local is reused afterward
    // (e.g. `fs.mkdir_all(base + "/sub")` followed by `base + "/sub"`).
    // A `zz_clone(...)` temp (already boxed outside native call args) is
    // left as-is to avoid double cloning.
    if !emitted.starts_with("zz_clone(") {
        if let Expr::Ident { name, .. } = e {
            // Use the C storage type (lookup_type), not the checker type
            // (checker_types). A float *parameter* is stored as a boxed
            // "zz_value" (e.g. "zz_value v0 = args[0]"), so lookup_type
            // returns "zz_value" and we must NOT re-box it as "zz_float(v0)".
            // Only raw C scalars (int64_t/double/bool) need boxing.
            if let Some(ctype) = names.lookup_type(name) {
                match ctype {
                    "int64_t" => return format!("zz_int({emitted})"),
                    "double" => return format!("zz_float({emitted})"),
                    "bool" => return format!("zz_bool({emitted})"),
                    _ => {}
                }
            }
        }
    }
    // Not a recognized scalar shape directly, but the emitted
    // expression may still be a raw C scalar (e.g., a nested
    // binary op lowered to `(int64_t)(a * b)`).
    if emitted.starts_with("(double)(") {
        format!("zz_float({emitted})")
    } else if emitted.starts_with("(int64_t)(") {
        format!("zz_int({emitted})")
    } else if emitted.starts_with("(bool)(") {
        format!("zz_bool({emitted})")
    } else {
        // Last-resort fallback: if the emitted expression is a
        // simple C identifier (e.g., "v0") whose name maps to a
        // scalar-typed local in NameCtx, box it accordingly.
        // Without this, an int64_t local gets passed unboxed to
        // `zz_binop` and the C compiler rejects the call with
        // "incompatible type for argument".
        //
        // `names.lookup_type` takes the original ZZ name, but we
        // only have the emitted C identifier here. The emitted
        // identifier is unique, so we scan the scope for any entry
        // whose C identifier matches `emitted` and whose type is
        // a scalar. Cell derefs (`(*_cellN)`, `(*(T*)env[i])`) are
        // matched the same way so captured scalars box correctly.
        if is_simple_ident(emitted)
            || emitted.starts_with("zz_global_")
            || emitted.starts_with("(*")
        {
            for entries in names.stack.values() {
                if let Some((cid, ty)) = entries.last() {
                    if cid == emitted {
                        match ty.as_str() {
                            "int64_t" => return format!("zz_int({emitted})"),
                            "double" => return format!("zz_float({emitted})"),
                            "bool" => return format!("zz_bool({emitted})"),
                            _ => {}
                        }
                    }
                }
            }
            for (cid, ty) in names.globals.values() {
                if cid == emitted {
                    match ty.as_str() {
                        "int64_t" => return format!("zz_int({emitted})"),
                        "double" => return format!("zz_float({emitted})"),
                        "bool" => return format!("zz_bool({emitted})"),
                        _ => {}
                    }
                }
            }
            for (cid, ty) in names.cap_deref.values() {
                if cid == emitted {
                    match ty.as_str() {
                        "int64_t" => return format!("zz_int({emitted})"),
                        "double" => return format!("zz_float({emitted})"),
                        "bool" => return format!("zz_bool({emitted})"),
                        _ => {}
                    }
                }
            }
        }
        emitted.to_string()
    }
}

/// Emit a guard expression using raw C scalar values (no zz_value boxing).
/// Guard comparisons (e.g., `n < 0`) need raw int64_t/double/bool, not
/// boxed zz_value structs. The `scrut_tmp` is the scrutinee's C zz_value
/// identifier — for the primary bound variable (same as pattern name), we
/// unbox scrut_tmp directly instead of looking up the potentially-stale
/// names stack. Other identifiers are looked up normally.
pub(crate) fn emit_guard_expr(
    e: &Expr,
    names: &NameCtx,
    scrut_tmp: &str,
    scrut_type: Option<&str>,
) -> String {
    match e {
        Expr::Ident { name, .. } => {
            // Look up via stack first, then globals. Scalar globals emit raw.
            if let Some(cid) = names.lookup(name) {
                // Flat (unboxed) scalar locals inside monomorphized bodies are
                // raw C scalars — emit the CID directly.
                if names.flat_locals.contains(name) {
                    return cid.to_string();
                }
                // `lookup_type` reports the storage ctype (`zz_value` for
                // boxed locals, `int64_t`/`double`/`bool` for raw scalar
                // locals). `checker_types` reports the logical ZZ type
                // (`Int`/`Float`/`Bool`) used to pick `.i`/`.f`/`.b` when
                // unboxing a `zz_value`. The two can differ: guard-hoisted
                // payload bindings are declared `zz_value {cid}` but are
                // logically scalars, so storage is `zz_value` while the
                // logical type is `Int` — they must unbox, not emit raw.
                let storage_ty = names.lookup_type(name);
                let logical_ty = names.checker_types.get(name).cloned();
                match storage_ty {
                    Some("int64_t") | Some("double") | Some("bool") => {
                        // Raw scalar storage: emit CID directly.
                        cid.to_string()
                    }
                    Some("zz_value") => {
                        // Boxed zz_value storage: extract the scalar before
                        // comparing in the guard.
                        match logical_ty.as_ref() {
                            Some(zz_checker::Type::Int) => format!("({cid}).i"),
                            Some(zz_checker::Type::Float) => format!("({cid}).f"),
                            Some(zz_checker::Type::Bool) => format!("({cid}).b"),
                            _ => scrut_tmp.to_string(),
                        }
                    }
                    _ => scrut_tmp.to_string(),
                }
            } else {
                // Fallback: use scrut_tmp's raw form based on its type
                match scrut_type {
                    Some("int64_t") => format!("({scrut_tmp}).i"),
                    Some("double") => format!("({scrut_tmp}).f"),
                    Some("bool") => format!("({scrut_tmp}).b"),
                    _ => format!("({scrut_tmp}).i"), // default int
                }
            }
        }
        Expr::Path { parts, .. } => {
            let joined = parts.join(".");
            if let Some(cid) = names.lookup(&joined) {
                let ty = names.lookup_type(&joined);
                match ty {
                    Some("int64_t") | Some("double") | Some("bool") => cid.to_string(),
                    _ => scrut_tmp.to_string(),
                }
            } else {
                scrut_tmp.to_string()
            }
        }
        Expr::Int { value, .. } => value.to_string(),
        Expr::Float { value, .. } => {
            if *value == value.floor() && value.abs() < 1e15 {
                format!("{value:.1}")
            } else {
                format!("{value}")
            }
        }
        Expr::Bool { value, .. } => if *value { "1" } else { "0" }.to_string(),
        Expr::Binary {
            op, left, right, ..
        } => {
            let l = emit_guard_expr(left, names, scrut_tmp, scrut_type);
            let r = emit_guard_expr(right, names, scrut_tmp, scrut_type);
            let op_str = match op {
                zz_frontend::ast::BinOp::Add => "+",
                zz_frontend::ast::BinOp::Sub => "-",
                zz_frontend::ast::BinOp::Mul => "*",
                zz_frontend::ast::BinOp::Div => "/",
                zz_frontend::ast::BinOp::Rem => "%",
                zz_frontend::ast::BinOp::Lt => "<",
                zz_frontend::ast::BinOp::Le => "<=",
                zz_frontend::ast::BinOp::Gt => ">",
                zz_frontend::ast::BinOp::Ge => ">=",
                zz_frontend::ast::BinOp::Eq => "==",
                zz_frontend::ast::BinOp::Ne => "!=",
                zz_frontend::ast::BinOp::And => "&&",
                zz_frontend::ast::BinOp::Or => "||",
                zz_frontend::ast::BinOp::BitAnd => "&",
                zz_frontend::ast::BinOp::BitOr => "|",
                zz_frontend::ast::BinOp::BitXor => "^",
                zz_frontend::ast::BinOp::Shl => "<<",
                zz_frontend::ast::BinOp::Shr => ">>",
                _ => "??",
            };
            format!("({l} {op_str} {r})")
        }
        Expr::Unary { op, expr, .. } => {
            let inner = emit_guard_expr(expr, names, scrut_tmp, scrut_type);
            match op {
                zz_frontend::ast::UnOp::Neg => format!("(-{inner})"),
                zz_frontend::ast::UnOp::Pos => format!("(+{inner})"),
                zz_frontend::ast::UnOp::Not => format!("(!{inner})"),
                zz_frontend::ast::UnOp::BitNot => format!("(~{inner})"),
            }
        }
        Expr::Paren { expr, .. } => {
            format!("({})", emit_guard_expr(expr, names, scrut_tmp, scrut_type))
        }
        _ => "1".to_string(),
    }
}

/// Return the unboxed C scalar expression for a binary operand. Used
/// after `scalar_operand_type` returns Some to build a raw C arithmetic
/// expression without going through `zz_binop`.
pub(crate) fn scalar_operand_c(e: &Expr, names: &NameCtx) -> Option<String> {
    match e {
        Expr::Int { value, .. } => Some(value.to_string()),
        Expr::Float { value, .. } => {
            if value.is_finite() {
                let s = if *value == (*value).floor() && (*value).abs() < 1e15 {
                    format!("{value:.1}")
                } else {
                    format!("{value}")
                };
                Some(s)
            } else {
                None
            }
        }
        Expr::Ident { name, .. } => {
            // Only locals whose C storage is a raw scalar qualify. Boxed
            // `zz_value` locals must go through the boxed path; flat arrays
            // hold raw C pointers, not scalars. Locals shadow globals, so
            // check the stack first, then fall back to module-level globals.
            if let Some((cid, ctype)) = names.stack.get(name).and_then(|v| v.last()) {
                return match ctype.as_str() {
                    "int64_t" | "double" | "bool" => Some(cid.to_string()),
                    _ => None,
                };
            }
            match names.globals.get(name) {
                Some((cid, ctype)) => match ctype.as_str() {
                    "int64_t" | "double" | "bool" => Some(cid.to_string()),
                    _ => None,
                },
                None => None,
            }
        }
        Expr::Path { parts, .. } => {
            let joined = parts.join(".");
            if names.stack.contains_key(&joined) {
                return None;
            }
            match names.globals.get(&joined) {
                Some((cid, ctype)) => match ctype.as_str() {
                    "int64_t" | "double" | "bool" => Some(cid.to_string()),
                    _ => None,
                },
                None => None,
            }
        }
        Expr::Unary { op, expr, .. } => {
            let inner = scalar_operand_c(expr, names)?;
            match op {
                zz_frontend::ast::UnOp::Neg => Some(format!("(-{inner})")),
                zz_frontend::ast::UnOp::Pos => Some(inner),
                zz_frontend::ast::UnOp::BitNot => Some(format!("(~{inner})")),
                zz_frontend::ast::UnOp::Not => {
                    if scalar_operand_type(expr, names) == Some("bool") {
                        Some(format!("(!{inner})"))
                    } else {
                        None
                    }
                }
            }
        }
        Expr::Paren { expr, .. } => scalar_operand_c(expr, names),
        Expr::Binary {
            op, left, right, ..
        } => {
            // `int(X) ?? default` with scalar X — mirror the type arm:
            // truncate X to int64_t (identity when already an int).
            if matches!(op, zz_frontend::ast::BinOp::Elvis) {
                if scalar_operand_type(e, names) != Some("int64_t") {
                    return None;
                }
                let Expr::Call { callee, args, .. } = left.as_ref() else {
                    return None;
                };
                let Expr::Ident { name, .. } = callee.as_ref() else {
                    return None;
                };
                if !(name == "int" || name == "std.int") || args.len() != 1 {
                    return None;
                }
                let arg = &args[0];
                let inner = scalar_operand_c(arg, names)?;
                return match scalar_operand_type(arg, names) {
                    Some("int64_t") => Some(inner),
                    // Outer `(int64_t)(` keeps every raw-scalar detector in
                    // this crate treating the result as an unboxed int.
                    Some("double") => Some(format!("(int64_t)(zz_i64_sat({inner}))")),
                    _ => None,
                };
            }
            // `float(X) ?? default` with scalar X — `zz_float_cast` never
            // fails on scalars, so the fallback is dead; widen int to
            // double, identity for double. The result is a raw `double`,
            // so wrap-recognizing detectors see an unboxed float.
            if matches!(op, zz_frontend::ast::BinOp::Elvis) {
                if scalar_operand_type(e, names) != Some("double") {
                    return None;
                }
                let Expr::Call { callee, args, .. } = left.as_ref() else {
                    return None;
                };
                let Expr::Ident { name, .. } = callee.as_ref() else {
                    return None;
                };
                if !(name == "float" || name == "std.float") || args.len() != 1 {
                    return None;
                }
                let arg = &args[0];
                let inner = scalar_operand_c(arg, names)?;
                return match scalar_operand_type(arg, names) {
                    Some("int64_t") => Some(format!("((double)({inner}))")),
                    Some("double") => Some(format!("({inner})")),
                    _ => None,
                };
            }
            // Must agree with scalar_operand_type's Binary fold: only
            // emit raw C when the fold classified this node.
            let t = scalar_operand_type(e, names)?;
            if t == "bool" {
                // Scalar comparison fold: raw C comparison yields a C bool.
                let l = scalar_operand_c(left, names)?;
                let r = scalar_operand_c(right, names)?;
                let c_op = match op {
                    zz_frontend::ast::BinOp::Lt => "<",
                    zz_frontend::ast::BinOp::Le => "<=",
                    zz_frontend::ast::BinOp::Gt => ">",
                    zz_frontend::ast::BinOp::Ge => ">=",
                    zz_frontend::ast::BinOp::Eq => "==",
                    zz_frontend::ast::BinOp::Ne => "!=",
                    _ => return None,
                };
                return Some(format!("({l} {c_op} {r})"));
            }
            debug_assert!(t == "int64_t" || t == "double");
            let l = scalar_operand_c(left, names)?;
            let r = scalar_operand_c(right, names)?;
            // `%` is only equivalent to the runtime op for integers with a
            // non-zero constant divisor: `zz_binop` traps on a zero divisor
            // and on `INT64_MIN % -1`, and C `%` on a double does not
            // compile. Float remainder mirrors `fmod` (what `zz_binop`
            // calls). Everything else must stay boxed.
            if matches!(op, zz_frontend::ast::BinOp::Rem) {
                if t == "double" {
                    return Some(format!("(fmod({l}, {r}))"));
                }
                let safe_divisor = matches!(
                    right.as_ref(),
                    Expr::Int { value, .. } if *value != 0
                );
                if !safe_divisor {
                    return None;
                }
                return Some(format!("({l} % {r})"));
            }
            let c_op = match op {
                zz_frontend::ast::BinOp::Add => "+",
                zz_frontend::ast::BinOp::Sub => "-",
                zz_frontend::ast::BinOp::Mul => "*",
                zz_frontend::ast::BinOp::BitAnd => "&",
                zz_frontend::ast::BinOp::BitOr => "|",
                zz_frontend::ast::BinOp::BitXor => "^",
                _ => return None,
            };
            Some(format!("({l} {c_op} {r})"))
        }
        Expr::Index { obj, index, .. } => {
            // Forwarding counterpart of the `scalar_operand_type`
            // Index arm: the element's eagerly-resolved raw C text.
            let Expr::Ident { name, .. } = obj.as_ref() else {
                return None;
            };
            let Expr::Int { value, .. } = index.as_ref() else {
                return None;
            };
            let (raw, _) = names.stack_array_elem(name, *value)?;
            Some(raw)
        }
        Expr::Field { obj, name, .. } => {
            // Raw struct field read on an unboxed local (`p.x` where `p` is
            // a `zz_struct_*` raw C value).
            if let Expr::Ident { name: obj_name, .. } = obj.as_ref() {
                // SROA: if `p` is a flat struct loop var, rewrite directly.
                if let Some((arr_cid, idx_var, _elem_ctype)) =
                    names.flat_struct_loop_vars.get(obj_name)
                {
                    let idx_text = names.lookup(idx_var).unwrap_or(idx_var).to_string();
                    return Some(format!("({arr_cid})[{idx_text}].{name}"));
                }
                let ctype = names.lookup_type(obj_name).unwrap_or("");
                if ctype.starts_with("zz_struct_") {
                    let cid = names.lookup(obj_name).unwrap_or(obj_name);
                    return Some(format!("({cid}).{name}"));
                }
            }
            None
        }
        _ => None,
    }
}
