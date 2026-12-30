//! Typed core ops: the only instructions that may appear in `.zzc`.
//!
//! Frontend-independent: names are [`StrId`], constants are [`ConstId`],
//! functions are [`FuncId`], spans travel in the parallel span array
//! (except [`Op::CallPath`]'s second span, which rides along).
//!
//! Stack effects are fixed per op (see [`verify`]); jumps use absolute
//! instruction indices within the owning function.
//!
//! [`verify`]: crate::verify

use crate::{ConstId, FuncId, Span, StrId};

/// Binary operators (mirror of the frontend's `BinOp`; order is fixed —
/// append only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Pow,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
    And,
    Or,
    Elvis,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
}

/// Unary operators (mirror of the frontend's `UnOp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Pos,
    Not,
    BitNot,
}

/// Match patterns. Literal payloads are pool references (only
/// int/float/str/bool consts are valid — enforced by [`verify`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Pattern {
    Wildcard,
    Binding(StrId),
    Lit(ConstId),
    Variant {
        name: StrId,
        arg: Option<Box<Pattern>>,
    },
    Tuple(Vec<Pattern>),
    Or(Vec<Pattern>),
}

/// Core bytecode instructions.
#[derive(Debug, Clone, PartialEq)]
pub enum Op {
    // ---- stack ----
    /// Push a pool constant.
    PushConst(ConstId),
    /// Discard the top of the stack.
    Pop,
    /// Rotate the top three stack values: `[a, b, c]` -> `[c, a, b]`.
    Rot3,
    /// Swap the top two stack values (left-to-right evaluation feeding
    /// value-below op layouts).
    Swap,
    /// Pop `n` values below the top, keeping the top.
    PopN(u16),
    /// Replace the top with `Bool(v.is_truthy())`.
    Truthy,
    /// Pop a value, push `Bool(tag_matches(v, ty))` — runtime type test for
    /// `if x is T`. `ty` is an `IsTy` discriminant.
    IsType {
        ty: u16,
    },

    // ---- variables ----
    /// Push the value bound to a name (env, then funcs, then natives).
    LoadVar(StrId),
    /// Push the value of a dotted path.
    LoadPath(Vec<StrId>),
    /// Pop a value, bind it in the current scope, push it back.
    DefineVar(StrId),
    /// Pop a value and assign it to a name (scope-chain walk).
    StoreVar(StrId),
    /// Pop a value and assign it to a dotted path.
    StorePath(Vec<StrId>),
    /// Pop a value and assign it to a dotted path, taking the root from its
    /// home (slot or env) and restoring it after the write. IR form of the
    /// VM's `VmOp::StorePathTake` — survives the bytecode round-trip so the
    /// VM can execute the take optimization instead of falling back to
    /// env-based `assign_path`.
    StorePathTake {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        parts: Vec<StrId>,
    },
    /// Push a compile-time-resolved local slot.
    LoadSlot(u16),
    /// Pop a value into a compile-time-resolved local slot.
    StoreSlot(u16),
    /// Take an env binding out (leaving `Unit`); falls back to the
    /// `LoadVar` chain with a clone for non-env bindings.
    TakeVar(StrId),

    // ---- move-take stores with dispatch semantics (stay core) ----
    /// Pop an element; take the named field out of the home object,
    /// push the element in, store the field back.
    VecPushField {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        field: StrId,
    },
    /// Pop an element; array fast path, else generic method call.
    VecPushMethod {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        method: StrId,
    },
    /// Pop a value; take the home, write `object.field = value`, restore.
    SetFieldTake {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        field: StrId,
    },
    /// Pop an index then a value; take the home, write
    /// `object.field[index] = value`, restore.
    SetFieldIndexTake {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        field: StrId,
    },
    /// Pop a right-hand side; take the home, take the field, apply
    /// `field OP rhs`, store back, restore.
    FieldBinopTake {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        field: StrId,
        op: BinOp,
    },
    /// Pop an index then a value; take the home container out, write
    /// `home[index] = value` in place, store it back. Fused `a[i] = v`:
    /// the container stays uniquely owned across the write, so arrays and
    /// dicts fill by index without deep-copying per element.
    StoreIndexTake {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
    },
    /// Pop a string rhs; take the home string, append rhs in place via
    /// `Arc::get_mut` when uniquely owned (clone otherwise), restore the
    /// home. Fused `s = s + rhs`.
    StrConcatTake {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
    },
    /// Pop a right-hand side; take the home string, prepend rhs in place via
    /// memmove when uniquely owned (clone otherwise), restore the home.
    /// Fused `s = rhs + s`: O(n) memmove instead of O(n²) allocate+copy both
    /// operands.
    StrPrependTake {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
    },
    /// Pop an index and a right-hand side; take the home container out, read
    /// `home[index]`, apply `op`, write the result back, store the home.
    /// Fused `a[i] += v`.
    CompoundIndexTake {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        op: BinOp,
    },
    /// Pop an index; take the home, clone one element of the field,
    /// restore the home, push the element.
    GetFieldIndex {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        field: StrId,
    },
    /// Take the home, push the length of the field, restore.
    LenField {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        field: StrId,
    },
    /// Copy a struct field straight into slot `dst`: `dst = home.field`,
    /// no container clone, no stack traffic.
    GetFieldSlotIdx {
        home_slot: Option<u16>,
        home_var: Option<StrId>,
        idx: u16,
        dst: u16,
    },
    /// Read `array[idx]` where both operands are slots: single bounds
    /// check, no tag loop. Result written to `dst`.
    /// When `safe` is `true`, the index is proven in bounds (e.g. a loop
    /// variable in `for i in 0..arr.len()`), so the VM skips bounds
    /// checking and indexes directly.
    IndexIntSlot {
        arr: u16,
        idx: u16,
        dst: u16,
        safe: bool,
    },
    /// Read `dict[key]` where key is an int slot: probes DictData.
    /// Result written to `dst`.
    IndexDictInt {
        dict: u16,
        key: u16,
        dst: u16,
    },

    // ---- fused slot fast paths (carried from the VM compiler) ----
    //
    // The VM compiler emits these for hot locals (`x = x + 1` shapes).
    // v3 carries them through the format instead of desugaring: the
    // interpreter runs them natively, and desugaring cost the cached-run
    // steady state ~2x on loop-shaped code (every iteration re-expanded
    // to three extra stack ops). Each op is *exactly* the core sequence
    // named in its doc comment — the sequence `lower` emitted before v3 —
    // so `lower::expand_fused` restores that stream byte for byte for
    // backends that re-specialize (the chunk→C emitter).
    //
    // The fast paths are guards, not types: a non-`Int` slot falls back to
    // the generic op with `Span::default()` (see `vm::runtime`), so keeping
    // them needs no type information and adds no semantics.
    /// `slot[dst] = Int(slot[dst] + slot[src])`; desugars to
    /// `LoadSlot dst; LoadSlot src; BinOp Add; StoreSlot dst`.
    SlotAddInt {
        dst: u16,
        src: u16,
    },
    /// `slot[slot] = Int(slot[slot] + 1)`; desugars to
    /// `LoadSlot s; PushConst 1; BinOp Add; StoreSlot s`.
    SlotInc {
        slot: u16,
    },
    /// `slot[dst] = Int(slot[dst] + imm)`; desugars to
    /// `LoadSlot dst; PushConst imm; BinOp Add; StoreSlot dst`.
    SlotAddIntImm {
        dst: u16,
        imm: i64,
    },
    /// `slot[dst] = Int(slot[dst] - imm)`; desugars to
    /// `LoadSlot dst; PushConst imm; BinOp Sub; StoreSlot dst`.
    SlotSubIntImm {
        dst: u16,
        imm: i64,
    },
    /// `slot[dst] = Int(slot[dst] * imm)`; desugars to
    /// `LoadSlot dst; PushConst imm; BinOp Mul; StoreSlot dst`.
    SlotMulIntImm {
        dst: u16,
        imm: i64,
    },
    /// Push `Bool(slot[a] < slot[b])`; desugars to
    /// `LoadSlot a; LoadSlot b; BinOp Lt`.
    SlotLessIntSlot {
        a: u16,
        b: u16,
    },
    /// Push `Bool(slot[a] < imm)`; desugars to
    /// `LoadSlot a; PushConst imm; BinOp Lt`.
    SlotLessIntImm {
        a: u16,
        imm: i64,
    },
    /// Push `Bool(slot[a] op slot[b])` for any comparison operator; desugars
    /// to `LoadSlot a; LoadSlot b; BinOp op`.
    SlotCmpIntSlot {
        a: u16,
        b: u16,
        op: BinOp,
    },
    /// Push `Bool(slot[a] op imm)` for any comparison operator; desugars to
    /// `LoadSlot a; PushConst imm; BinOp op`.
    SlotCmpIntImm {
        a: u16,
        imm: i64,
        op: BinOp,
    },
    /// Push `Bool(slot[a] op const c)`; desugars to
    /// `LoadSlot a; PushConst c; BinOp op`. Used for non-`Int` literals,
    /// which have no immediate form.
    SlotCmpConst {
        a: u16,
        k: ConstId,
        op: BinOp,
    },
    /// `slot[dst] = Int(slot[lhs] op slot[rhs])`; desugars to
    /// `LoadSlot lhs; LoadSlot rhs; BinOp op; StoreSlot dst`.
    SlotBinaryInt {
        dst: u16,
        lhs: u16,
        rhs: u16,
        op: BinOp,
    },
    /// `slot[dst] = Int(slot[lhs] op imm)`; desugars to
    /// `LoadSlot lhs; PushConst imm; BinOp op; StoreSlot dst`.
    SlotBinaryIntImm {
        dst: u16,
        lhs: u16,
        imm: i64,
        op: BinOp,
    },
    /// Push `Int(slot[a] op imm)`; desugars to
    /// `LoadSlot a; PushConst imm; BinOp op`.
    ///
    /// Value-position arithmetic: `SlotBinaryIntImm` needs a destination
    /// slot, so it cannot express `fib(n - 1)` in argument position.
    PushSlotIntImm {
        a: u16,
        imm: i64,
        op: BinOp,
    },
    /// Jump to `target` unless `Bool(slot[a] op imm)` holds; desugars to
    /// `LoadSlot a; PushConst imm; BinOp op; JumpIfFalse`.
    ///
    /// The fused form of an `if` guard (`if i < n`): the compare's `Bool`
    /// never reaches the stack. `while` tests keep the two-op shape, because
    /// `WhileCond` carries the back-edge and `break` bookkeeping.
    JumpIfFalseSlotCmpIntImm {
        a: u16,
        imm: i64,
        op: BinOp,
        target: u32,
    },
    /// Jump to `target` unless `Bool(slot[a] op slot[b])` holds; desugars to
    /// `LoadSlot a; LoadSlot b; BinOp op; JumpIfFalse`.
    JumpIfFalseSlotCmpIntSlot {
        a: u16,
        b: u16,
        op: BinOp,
        target: u32,
    },

    // ---- typed integer arithmetic (wrap; trap MIN/-1, MIN%-1, div0) ----
    IntAdd,
    IntSub,
    IntMul,
    IntDiv,
    IntRem,
    IntNeg,
    /// Generic `a op b` (int/float/str semantics).
    BinOp(BinOp),
    /// Generic `op v`.
    UnOp(UnOp),

    // ---- control flow ----
    Jump(u32),
    /// Pop a value; jump if falsy.
    JumpIfFalse(u32),
    /// Pop a value; jump if truthy.
    JumpIfTrue(u32),
    /// Pop a value; error unless bool; jump if false.
    JumpIfFalseBool(u32),
    /// Pop a value and return it from the current frame.
    Return,

    // ---- loops ----
    /// Pop an iterable; push it back plus a counter and a loop frame.
    ForSetup {
        exit: u32,
        header: u32,
        num_vars: u8,
    },
    /// Advance a `for` loop or exit when exhausted.
    ///
    /// Loops are laid out rotated (v4): the test is the loop's last op
    /// and jumps forward into the body, so a non-exhausted iteration
    /// costs one dispatch instead of a test plus a back-edge `Jump`.
    /// Backends that want the historical layout (`ForNext` header,
    /// straight-line body, `Jump` back-edge) call
    /// [`crate::lower::derotate_loops`] first.
    ForNext {
        vars: Vec<StrId>,
        exit: u32,
        /// Body entry for a non-exhausted iteration. In the rotated
        /// layout this precedes the op; in the historical layout it is
        /// simply `pc + 1`.
        body: u32,
        in_env: bool,
    },
    /// Push a `while` loop frame.
    WhileSetup {
        exit: u32,
        header: u32,
    },
    /// Pop the condition (must be bool); exit when falsy.
    WhileCond {
        exit: u32,
    },
    /// Exit the innermost loop.
    Break,
    /// Jump to the innermost loop's header.
    Continue,
    /// Pop a value as the innermost loop's result.
    SetLoopResult,
    /// Loop-header safepoint (stack-neutral timeslice check).
    Safepoint,

    // ---- collections ----
    /// Pop `n` values, push an array.
    MakeArray(u16),
    /// Pop a tuple/array, push its elements.
    UnpackTuple(u8),
    /// Pop a value and an array; push the array with the value appended.
    ArrayPush,
    /// Pop an index, a value, and an array; push the array with the value
    /// inserted at the index (shifting later elements right). Stack: [arr,
    /// idx, item] -> [arr_with_item]. Mirrors `zz_vec_insert`.
    ArrayInsert,
    /// Pop `2n` values (key/value pairs), push a dict.
    MakeDict(u16),
    /// Pop an index and an object; push `object[index]`.
    IndexOp,
    /// Pop value, index, object; write `object[index] = value`; push
    /// the object back. Operands evaluate base, index, value (§7).
    StoreIndexOp,
    /// Pop rhs, index, object; single-evaluation compound store.
    CompoundIndexOp {
        op: BinOp,
    },
    /// Pop end, start, object; push the slice.
    SliceOp,
    /// Pop end, pop start; push a range.
    MakeRange,

    // ---- structs ----
    /// Pop `fields.len()` values, build a struct instance.
    MakeStruct {
        name: StrId,
        fields: Vec<StrId>,
    },
    /// Pop an object, push `object.field`.
    GetField(StrId),
    /// Pop an object, push `object.fields[idx]`.
    GetFieldIdx(u16),
    /// Pop a value and an object; write `object.field = value`; push
    /// the object back. Operands evaluate base, then value (§7).
    SetField(StrId),
    /// Pop a value and an object; write `object.fields[idx] = value`.
    SetFieldIdx(u16),
    /// Pop a value and an object; compound field store.
    CompoundFieldOp {
        name: StrId,
        op: BinOp,
    },
    /// Register a struct definition (name → ordered fields).
    RegisterStruct {
        name: StrId,
        fields: Vec<StrId>,
    },
    /// Register a user enum (name → variants with payload flags).
    RegisterEnum {
        name: StrId,
        variants: Vec<(StrId, bool)>,
    },
    /// Pop `argc` payloads, push a qualified enum variant value.
    MakeEnum {
        enum_name: StrId,
        variant: StrId,
        argc: u16,
    },

    // ---- closures ----
    /// Create a closure from a tabled body, capturing the env.
    MakeClosure {
        func: FuncId,
    },
    /// Create a named function value, register it, push unit.
    MakeFunc {
        func: FuncId,
    },
    /// Fused `task.spawn(closure-literal)`; creation env captured.
    SpawnClosure {
        func: FuncId,
    },

    // ---- variants ----
    /// Pop an optional argument, push an Option/Result variant.
    MakeVariant {
        name: StrId,
        has_arg: bool,
    },

    // ---- pattern matching ----
    MatchArm {
        pat: Pattern,
        next: u32,
        has_env: bool,
        restore: bool,
    },
    MatchGuard {
        next: u32,
        has_env: bool,
    },
    MatchError,
    IfLetMatch {
        pat: Pattern,
        els: u32,
        has_env: bool,
    },
    /// Unwrap Option/Result or return the None/Err variant.
    TryOp,

    // ---- elvis ----
    Elvis,
    ElvisResult,

    // ---- calls ----
    /// Pop `argc` args and the callee; call; push the result.
    /// Callee, then args, left-to-right (§7).
    Call {
        argc: u16,
    },
    /// Dotted-path call with receiver-first method semantics.
    CallPath {
        parts: Vec<StrId>,
        argc: u16,
        pspan: Span,
    },
    /// Call a method on a slot-loaded receiver.
    CallMethod {
        name: StrId,
        argc: u16,
    },
    /// Direct native call by name, bypassing resolution.
    CallNative {
        name: StrId,
        argc: u16,
    },

    // ---- fmt ----
    /// Pop `n` values, push their concatenated Display forms.
    Concat(u16),
    /// Pop a format spec and a value, push the formatted string.
    FormatValue,
    /// Pop `nparams` bound values + template parts, push the SQL
    /// template then re-push each bound value in order.
    DbQuery {
        nparams: u16,
    },

    // ---- scopes ----
    EnterScope,
    ExitScope,
    /// Record a deferred closure (LIFO at scope exit).
    DeferRecord,

    // ---- shared mutable state (D1/D2/D3/D9) ----
    /// Push the value of a `state` binding from the shared registry.
    LoadState {
        name: StrId,
    },
    /// Pop a value and store it into a `state` binding in the shared registry.
    StoreState {
        name: StrId,
    },
    /// Pop an index then a value; read `state[index]`, apply `op` against
    /// the value, write the result back. All under one lock acquisition.
    RmwState {
        name: StrId,
        op: BinOp,
    },
    /// Execute `body` while holding the state lock. `body` is a tabled
    /// function id whose chunk is the atomic body (compiled like a closure).
    Atomic {
        body: FuncId,
    },
    /// Begin a batched state-read region (VM batch state reads).
    StateBatchBegin,
    /// End a batched state-read region (VM batch state reads).
    StateBatchEnd,
}

impl Op {
    /// Stable tag for the codec. Append-only: never reuse a tag.
    pub fn tag(&self) -> u16 {
        match self {
            Op::PushConst(_) => 0,
            Op::Pop => 1,
            Op::Swap => 74,
            Op::PopN(_) => 2,
            Op::Truthy => 3,
            Op::LoadVar(_) => 4,
            Op::LoadPath(_) => 5,
            Op::DefineVar(_) => 6,
            Op::StoreVar(_) => 7,
            Op::StorePath(_) => 8,
            Op::StorePathTake { .. } => 108,
            Op::LoadSlot(_) => 9,
            Op::StoreSlot(_) => 10,
            Op::TakeVar(_) => 11,
            Op::VecPushField { .. } => 12,
            Op::VecPushMethod { .. } => 13,
            Op::SetFieldTake { .. } => 75,
            Op::SetFieldIndexTake { .. } => 76,
            Op::StoreIndexTake { .. } => 87,
            Op::StrConcatTake { .. } => 107,
            Op::StrPrependTake { .. } => 111,
            Op::CompoundIndexTake { .. } => 88,
            Op::FieldBinopTake { .. } => 77,
            Op::GetFieldIndex { .. } => 78,
            Op::LenField { .. } => 79,
            Op::GetFieldSlotIdx { .. } => 95,
            Op::IndexIntSlot { .. } => 96,
            Op::IndexDictInt { .. } => 97,
            Op::SlotAddInt { .. } => 80,
            Op::SlotInc { .. } => 81,
            Op::SlotAddIntImm { .. } => 82,
            Op::SlotSubIntImm { .. } => 99,
            Op::SlotMulIntImm { .. } => 100,
            Op::SlotLessIntSlot { .. } => 83,
            Op::SlotLessIntImm { .. } => 84,
            Op::SlotBinaryInt { .. } => 85,
            Op::SlotBinaryIntImm { .. } => 86,
            Op::SlotCmpIntSlot { .. } => 89,
            Op::SlotCmpIntImm { .. } => 90,
            Op::SlotCmpConst { .. } => 91,
            Op::PushSlotIntImm { .. } => 92,
            Op::JumpIfFalseSlotCmpIntImm { .. } => 93,
            Op::JumpIfFalseSlotCmpIntSlot { .. } => 94,
            Op::IntAdd => 14,
            Op::IntSub => 15,
            Op::IntMul => 16,
            Op::IntDiv => 17,
            Op::IntRem => 18,
            Op::IntNeg => 19,
            Op::BinOp(_) => 20,
            Op::UnOp(_) => 21,
            Op::Jump(_) => 22,
            Op::JumpIfFalse(_) => 23,
            Op::JumpIfTrue(_) => 24,
            Op::JumpIfFalseBool(_) => 25,
            Op::Return => 26,
            Op::ForSetup { .. } => 27,
            Op::ForNext { .. } => 28,
            Op::WhileSetup { .. } => 29,
            Op::WhileCond { .. } => 30,
            Op::Break => 31,
            Op::Continue => 32,
            Op::SetLoopResult => 33,
            Op::Safepoint => 34,
            Op::MakeArray(_) => 35,
            Op::UnpackTuple(_) => 36,
            Op::ArrayPush => 37,
            Op::MakeDict(_) => 38,
            Op::IndexOp => 39,
            Op::StoreIndexOp => 40,
            Op::CompoundIndexOp { .. } => 41,
            Op::SliceOp => 42,
            Op::MakeRange => 43,
            Op::MakeStruct { .. } => 44,
            Op::GetField(_) => 45,
            Op::GetFieldIdx(_) => 46,
            Op::SetField(_) => 47,
            Op::SetFieldIdx(_) => 48,
            Op::CompoundFieldOp { .. } => 49,
            Op::RegisterStruct { .. } => 50,
            Op::RegisterEnum { .. } => 51,
            Op::MakeEnum { .. } => 52,
            Op::MakeClosure { .. } => 53,
            Op::MakeFunc { .. } => 54,
            Op::SpawnClosure { .. } => 55,
            Op::MakeVariant { .. } => 56,
            Op::MatchArm { .. } => 57,
            Op::MatchGuard { .. } => 58,
            Op::MatchError => 59,
            Op::IfLetMatch { .. } => 60,
            Op::TryOp => 61,
            Op::Elvis => 62,
            Op::ElvisResult => 63,
            Op::Call { .. } => 64,
            Op::CallPath { .. } => 65,
            Op::CallMethod { .. } => 66,
            Op::CallNative { .. } => 67,
            Op::Concat(_) => 68,
            Op::FormatValue => 69,
            Op::DbQuery { .. } => 70,
            Op::EnterScope => 71,
            Op::ExitScope => 72,
            Op::DeferRecord => 73,
            Op::LoadState { .. } => 101,
            Op::StoreState { .. } => 102,
            Op::RmwState { .. } => 103,
            Op::Atomic { .. } => 104,
            Op::StateBatchBegin => 105,
            Op::StateBatchEnd => 106,
            Op::ArrayInsert => 109,
            Op::Rot3 => 110,
            Op::IsType { .. } => 112,
        }
    }

    /// Short stable name for `zz dis`.
    pub fn name(&self) -> &'static str {
        match self {
            Op::PushConst(_) => "const",
            Op::Pop => "pop",
            Op::Rot3 => "rot3",
            Op::Swap => "swap",
            Op::PopN(_) => "popn",
            Op::Truthy => "truthy",
            Op::IsType { .. } => "istype",
            Op::LoadVar(_) => "load",
            Op::LoadPath(_) => "loadpath",
            Op::DefineVar(_) => "define",
            Op::StoreVar(_) => "store",
            Op::StorePath(_) => "storepath",
            Op::StorePathTake { .. } => "storepathtake",
            Op::LoadSlot(_) => "loadslot",
            Op::StoreSlot(_) => "storeslot",
            Op::TakeVar(_) => "take",
            Op::VecPushField { .. } => "vecpushfield",
            Op::VecPushMethod { .. } => "vecpushmethod",
            Op::SetFieldTake { .. } => "setfieldtake",
            Op::SetFieldIndexTake { .. } => "setfieldindextake",
            Op::StoreIndexTake { .. } => "storeindextake",
            Op::StrConcatTake { .. } => "strconctake",
            Op::StrPrependTake { .. } => "strprependtake",
            Op::CompoundIndexTake { .. } => "compoundindextake",
            Op::FieldBinopTake { .. } => "fieldbinoptake",
            Op::GetFieldIndex { .. } => "getfieldindex",
            Op::LenField { .. } => "lenfield",
            Op::GetFieldSlotIdx { .. } => "getfieldslotidx",
            Op::IndexIntSlot { .. } => "indexintslot",
            Op::IndexDictInt { .. } => "indexdictint",
            Op::SlotAddInt { .. } => "slotaddint",
            Op::SlotInc { .. } => "slotinc",
            Op::SlotAddIntImm { .. } => "slotaddintimm",
            Op::SlotSubIntImm { .. } => "slotsubintimm",
            Op::SlotMulIntImm { .. } => "slotmulintimm",
            Op::SlotLessIntSlot { .. } => "slotlessintslot",
            Op::SlotLessIntImm { .. } => "slotlessintimm",
            Op::SlotBinaryInt { .. } => "slotbinint",
            Op::SlotBinaryIntImm { .. } => "slotbinintimm",
            Op::SlotCmpIntSlot { .. } => "slotcmpintslot",
            Op::SlotCmpIntImm { .. } => "slotcmpintimm",
            Op::SlotCmpConst { .. } => "slotcmpconst",
            Op::PushSlotIntImm { .. } => "pushslotintimm",
            Op::JumpIfFalseSlotCmpIntImm { .. } => "jumpiffalseslotcmpintimm",
            Op::JumpIfFalseSlotCmpIntSlot { .. } => "jumpiffalseslotcmpintslot",
            Op::IntAdd => "iadd",
            Op::IntSub => "isub",
            Op::IntMul => "imul",
            Op::IntDiv => "idiv",
            Op::IntRem => "irem",
            Op::IntNeg => "ineg",
            Op::BinOp(_) => "binop",
            Op::UnOp(_) => "unop",
            Op::Jump(_) => "jmp",
            Op::JumpIfFalse(_) => "jf",
            Op::JumpIfTrue(_) => "jt",
            Op::JumpIfFalseBool(_) => "jfb",
            Op::Return => "ret",
            Op::ForSetup { .. } => "forsetup",
            Op::ForNext { .. } => "fornext",
            Op::WhileSetup { .. } => "whilesetup",
            Op::WhileCond { .. } => "whilecond",
            Op::Break => "break",
            Op::Continue => "continue",
            Op::SetLoopResult => "setloopresult",
            Op::Safepoint => "safepoint",
            Op::MakeArray(_) => "makearray",
            Op::UnpackTuple(_) => "unpack",
            Op::ArrayPush => "arraypush",
            Op::ArrayInsert => "arrayinsert",
            Op::MakeDict(_) => "makedict",
            Op::IndexOp => "index",
            Op::StoreIndexOp => "storeindex",
            Op::CompoundIndexOp { .. } => "compoundindex",
            Op::SliceOp => "slice",
            Op::MakeRange => "makerange",
            Op::MakeStruct { .. } => "makestruct",
            Op::GetField(_) => "getfield",
            Op::GetFieldIdx(_) => "getfieldidx",
            Op::SetField(_) => "setfield",
            Op::SetFieldIdx(_) => "setfieldidx",
            Op::CompoundFieldOp { .. } => "compoundfield",
            Op::RegisterStruct { .. } => "regstruct",
            Op::RegisterEnum { .. } => "regenum",
            Op::MakeEnum { .. } => "makeenum",
            Op::MakeClosure { .. } => "makeclosure",
            Op::MakeFunc { .. } => "makefunc",
            Op::SpawnClosure { .. } => "spawnclosure",
            Op::MakeVariant { .. } => "makevariant",
            Op::MatchArm { .. } => "matcharm",
            Op::MatchGuard { .. } => "matchguard",
            Op::MatchError => "matcherror",
            Op::IfLetMatch { .. } => "iflet",
            Op::TryOp => "try",
            Op::Elvis => "elvis",
            Op::ElvisResult => "elvisresult",
            Op::Call { .. } => "call",
            Op::CallPath { .. } => "callpath",
            Op::CallMethod { .. } => "callmethod",
            Op::CallNative { .. } => "callnative",
            Op::Concat(_) => "concat",
            Op::FormatValue => "formatvalue",
            Op::DbQuery { .. } => "dbquery",
            Op::EnterScope => "enterscope",
            Op::ExitScope => "exitscope",
            Op::DeferRecord => "defer",
            Op::LoadState { .. } => "loadstate",
            Op::StoreState { .. } => "storestate",
            Op::RmwState { .. } => "rmwstate",
            Op::Atomic { .. } => "atomic",
            Op::StateBatchBegin => "statebatchbegin",
            Op::StateBatchEnd => "statebatchend",
        }
    }

    /// Highest frame slot this op reads or writes; `None` when it names no
    /// slot. Single source of truth for frame extents: lowering sizes the
    /// locals table with it and the verifier re-checks the same set, so a
    /// slot can never be named by an op and missed by the table. Covers
    /// the ops that name slots directly — the home-carrying take ops name
    /// one too, but always alongside the load/store their sequence opens
    /// with, so they add nothing here (and adding them would resize
    /// existing tables for no correctness gain).
    pub fn slot_extent(&self) -> Option<u16> {
        let mut max: Option<u16> = None;
        self.for_each_slot(|s| max = Some(max.map_or(s, |m: u16| m.max(s))));
        max
    }

    /// Call `f` with every frame slot this op reads or writes (order is
    /// unspecified). [`Op::slot_extent`] is defined through this, so the
    /// extents lowering and verification agree on are the same set by
    /// construction.
    pub fn for_each_slot(&self, mut f: impl FnMut(u16)) {
        match self {
            Op::LoadSlot(s) | Op::StoreSlot(s) | Op::SlotInc { slot: s } => f(*s),
            Op::SlotAddInt { dst, src }
            | Op::SlotLessIntSlot { a: dst, b: src }
            | Op::SlotCmpIntSlot { a: dst, b: src, .. }
            | Op::JumpIfFalseSlotCmpIntSlot { a: dst, b: src, .. } => {
                f(*dst);
                f(*src);
            }
            Op::SlotAddIntImm { dst, .. }
            | Op::SlotSubIntImm { dst, .. }
            | Op::SlotMulIntImm { dst, .. }
            | Op::SlotLessIntImm { a: dst, .. }
            | Op::SlotCmpIntImm { a: dst, .. }
            | Op::PushSlotIntImm { a: dst, .. }
            | Op::JumpIfFalseSlotCmpIntImm { a: dst, .. }
            | Op::SlotCmpConst { a: dst, .. } => f(*dst),
            Op::SlotBinaryInt { dst, lhs, rhs, .. } => {
                f(*dst);
                f(*lhs);
                f(*rhs);
            }
            Op::SlotBinaryIntImm { dst, lhs, .. } => {
                f(*dst);
                f(*lhs);
            }
            _ => {}
        }
    }
}
