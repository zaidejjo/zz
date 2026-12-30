// ZZ native runtime — entry point and core operations.
//
// Truthiness, arithmetic, call machinery, io/math/time/env/fs/
// encoding natives, channels, spawn, TCP, HTTP, and the entry point.
#include "runtime.h"

#include <stdatomic.h>

// `struct zz_chan` carries `__attribute__((aligned(64)))` members
// (ring_head / ring_tail), so it must be allocated with 64-byte alignment;
// plain `malloc` only guarantees max_align_t (16 bytes on x86-64) and the
// runtime panics on misaligned member access. `aligned_alloc` requires the
// size to be a multiple of the alignment, so round up.
//
// MinGW's `<stdlib.h>` does not declare `aligned_alloc`, so key on `_WIN32`
// (covers MSVC, clang-cl and zig cc GNU) rather than `_MSC_VER`.
#if defined(_WIN32)
#include <malloc.h>
#define ZZ_ALIGNED_ALLOC(size, align) _aligned_malloc((size), (align))
#define ZZ_ALIGNED_FREE(p) _aligned_free((p))
#else
#define ZZ_ALIGNED_ALLOC(size, align) aligned_alloc((align), (size))
#define ZZ_ALIGNED_FREE(p) free((p))
#endif

// ---- truthiness --------------------------------------------------------
bool zz_truthy(zz_value v) {
    switch (v.tag) {
    case ZZ_BOOL:
        return v.b;
    case ZZ_INT:
        return v.i != 0;
    case ZZ_FLOAT:
        return v.f != 0.0;
    case ZZ_STR:
        return v.s->len > 0;
    case ZZ_UNIT:
        return false;
    case ZZ_JSON:
        return v.payload && zz_truthy(*v.payload);
    default:
        return true;
    }
}

// ---- arithmetic --------------------------------------------------------
zz_value zz_neg(zz_value a) {
    if (a.tag == ZZ_INT)
        // `-INT64_MIN` is signed overflow (UB); wrap to INT64_MIN to match
        // the VM (and the fixture contract: negating i64::MIN wraps to itself).
        return zz_int(a.i == INT64_MIN ? INT64_MIN : -a.i);
    if (a.tag == ZZ_FLOAT)
        return zz_float(-a.f);
    return zz_unit();
}

zz_value zz_not(zz_value a) {
    return zz_bool(!zz_truthy(a));
}

zz_value zz_bitnot(zz_value a) {
    if (a.tag == ZZ_INT)
        return zz_int(~a.i);
    return zz_unit();
}

static double dpow(double a, double b) {
    if (b == 0)
        return 1;
    double r = 1;
    double base = a;
    int64_t n = (int64_t)b;
    bool neg = n < 0;
    if (neg)
        n = -n;
    while (n > 0) {
        if (n & 1)
            r *= base;
        base *= base;
        n >>= 1;
    }
    return neg ? 1.0 / r : r;
}

// Deep value equality for `==`/`!=` (mirrors the VM's `Value::PartialEq`):
// structs compare by type name + fields, dicts by key/value pairs,
// arrays (and tuples) element-wise, strings by bytes, numerics with
// int/float mixing. Mismatched types compare as unequal.
static int zz_str_bytes_eq(const zz_str *a, const zz_str *b) {
    if (a == b)
        return 1;
    if (!a || !b)
        return 0;
    if (a->len != b->len)
        return 0;
    if (a->len == 0)
        return 1;
    return memcmp(zz_str_cptr(a), zz_str_cptr(b), a->len) == 0;
}

int zz_values_equal(zz_value a, zz_value b) {
    if (a.tag == ZZ_INT && b.tag == ZZ_INT)
        return a.i == b.i;
    if ((a.tag == ZZ_INT || a.tag == ZZ_FLOAT) &&
        (b.tag == ZZ_INT || b.tag == ZZ_FLOAT)) {
        double x = a.tag == ZZ_FLOAT ? a.f : (double)a.i;
        double y = b.tag == ZZ_FLOAT ? b.f : (double)b.i;
        return x == y;
    }
    if (a.tag != b.tag)
        return 0;
    switch (a.tag) {
    case ZZ_UNIT:
        return 1;
    case ZZ_BOOL:
        return a.b == b.b;
    case ZZ_STR:
        return zz_str_bytes_eq(a.s, b.s);
    case ZZ_BYTES: {
        if (!a.bytes || !b.bytes)
            return a.bytes == b.bytes;
        if (a.bytes->len != b.bytes->len)
            return 0;
        if (a.bytes->len == 0)
            return 1;
        return memcmp(a.bytes->buf->data + a.bytes->off,
                      b.bytes->buf->data + b.bytes->off, a.bytes->len) == 0;
    }
    case ZZ_ARRAY:
    case ZZ_TUPLE: {
        zz_array *aa = a.arr, *bb = b.arr;
        if (!aa || !bb)
            return aa == bb;
        if (aa->len != bb->len)
            return 0;
        for (size_t i = 0; i < aa->len; i++) {
            if (!zz_values_equal(aa->items[i], bb->items[i]))
                return 0;
        }
        return 1;
    }
    case ZZ_DICT: {
        zz_dict *da = a.dict, *db = b.dict;
        if (!da || !db) return da == db;
        if (da->len != db->len) return 0;
        if (da->len == 0) return 1;
        // Build a hash index for db's entries so each da key lookup is O(1)
        // instead of O(n) — the old nested scan made dict == O(n²). Falls
        // back to linear scan when any key is non-hashable or alloc fails.
        size_t cap = 16;
        while (cap - (cap >> 2) < da->len) cap <<= 1;
        size_t *idx = (size_t *)malloc(cap * sizeof(size_t));
        if (!idx) goto dict_linear;
        memset(idx, 0, cap * sizeof(size_t));
        size_t mask = cap - 1;
        int ok = 1;
        for (size_t i = 0; i < db->len && ok; i++) {
            size_t h;
            if (!zz_dict_key_hash(db->entries[i].key, &h)) { ok = 0; break; }
            size_t j = h & mask;
            while (idx[j] != 0) j = (j + 1) & mask;
            idx[j] = i + 1;
        }
        if (ok) {
            for (size_t i = 0; i < da->len; i++) {
                zz_dict_entry *e = &da->entries[i];
                size_t h;
                if (!zz_dict_key_hash(e->key, &h)) { ok = 0; break; }
                size_t j = h & mask;
                int found = 0;
                while (idx[j] != 0) {
                    zz_dict_entry *f = &db->entries[idx[j] - 1];
                    if (zz_key_eq(e->key, f->key)) {
                        if (!zz_values_equal(e->val, f->val)) { free(idx); return 0; }
                        found = 1;
                        break;
                    }
                    j = (j + 1) & mask;
                }
                if (!found) { free(idx); return 0; }
            }
            if (ok) {
                free(idx);
                return 1;
            }
            // A `da` key turned out non-hashable mid-scan: fall through to the
            // linear lane. `idx` is freed once below — freeing here too would
            // double-free.
        }
        free(idx);
    dict_linear:
        for (size_t i = 0; i < da->len; i++) {
            zz_dict_entry *e = &da->entries[i];
            int found = 0;
            for (size_t j = 0; j < db->len; j++) {
                zz_dict_entry *f = &db->entries[j];
                if (zz_key_eq(e->key, f->key)) {
                    if (!zz_values_equal(e->val, f->val)) return 0;
                    found = 1;
                    break;
                }
            }
            if (!found) return 0;
        }
        return 1;
    }
    case ZZ_OBJECT: {
        zz_object *oa = a.obj, *ob = b.obj;
        if (!oa || !ob)
            return oa == ob;
        if (oa->len != ob->len)
            return 0;
        if (oa->type_name || ob->type_name) {
            if (!oa->type_name || !ob->type_name)
                return 0;
            if (strcmp(oa->type_name, ob->type_name) != 0)
                return 0;
        }
        for (size_t i = 0; i < oa->len; i++) {
            zz_value an = oa->fields[i * 2], bn = ob->fields[i * 2];
            zz_value av = oa->fields[i * 2 + 1], bv = ob->fields[i * 2 + 1];
            if (an.tag != ZZ_STR || bn.tag != ZZ_STR)
                return 0;
            if (!zz_str_bytes_eq(an.s, bn.s))
                return 0;
            if (!zz_values_equal(av, bv))
                return 0;
        }
        return 1;
    }
    case ZZ_OPTION_NONE:
        return 1;
    case ZZ_OPTION_SOME:
    case ZZ_RESULT_OK:
    case ZZ_RESULT_ERR:
    case ZZ_JSON: {
        if (!a.payload || !b.payload)
            return a.payload == b.payload;
        return zz_values_equal(*a.payload, *b.payload);
    }
    case ZZ_RANGE: {
        // Structural equality on (start, end, step), mirroring the VM.
        // A missing payload degrades to the old start-marker comparison
        // so partially-initialized values still compare sanely.
        const zz_range *ra = a.range, *rb = b.range;
        if (!ra || !rb) return a.i == b.i;
        return ra->start == rb->start && ra->end == rb->end && ra->step == rb->step;
    }
    default:
        return 0;
    }
}

zz_value zz_binop(int op, zz_value a, zz_value b) {
    // int fast path
    if (a.tag == ZZ_INT && b.tag == ZZ_INT) {
        switch (op) {
        case ZZOP_ADD:
            return zz_int(a.i + b.i);
        case ZZOP_SUB:
            return zz_int(a.i - b.i);
        case ZZOP_MUL:
            return zz_int(a.i * b.i);
        case ZZOP_DIV:
            if (b.i == 0) {
                fprintf(stderr, "zz error: integer division by zero (%lld / %lld)\n",
                        (long long)a.i, (long long)b.i);
                exit(1);
            }
            if (a.i == INT64_MIN && b.i == -1) {
                fprintf(stderr, "zz error: integer overflow in division (%lld / %lld)\n",
                        (long long)a.i, (long long)b.i);
                exit(1);
            }
            return zz_int(a.i / b.i);
        case ZZOP_REM:
            if (b.i == 0) {
                fprintf(stderr, "zz error: integer modulo by zero (%lld %% %lld)\n",
                        (long long)a.i, (long long)b.i);
                exit(1);
            }
            if (a.i == INT64_MIN && b.i == -1) {
                fprintf(stderr, "zz error: integer overflow in modulo (%lld %% %lld)\n",
                        (long long)a.i, (long long)b.i);
                exit(1);
            }
            return zz_int(a.i % b.i);
        case ZZOP_POW:
            // Integer power traps on negative exponents (VM parity);
            // float pow handles them as reciprocals below.
            if (b.i < 0) {
                fprintf(stderr, "zz error: negative exponent for integer power\n");
                exit(1);
            }
            return zz_int((int64_t)dpow((double)a.i, (double)b.i));
        case ZZOP_EQ:
            return zz_bool(a.i == b.i);
        case ZZOP_NE:
            return zz_bool(a.i != b.i);
        case ZZOP_LT:
            return zz_bool(a.i < b.i);
        case ZZOP_GT:
            return zz_bool(a.i > b.i);
        case ZZOP_LE:
            return zz_bool(a.i <= b.i);
        case ZZOP_GE:
            return zz_bool(a.i >= b.i);
        case ZZOP_AND:
            return zz_int(a.i & b.i);
        case ZZOP_OR:
            return zz_int(a.i | b.i);
        case ZZOP_XOR:
            return zz_int(a.i ^ b.i);
        case ZZOP_SHL: {
            if (b.i < 0) {
                fprintf(stderr, "zz error: negative shift count for `<<`\n");
                exit(1);
            }
            // Masked `int` count: well-defined for all inputs, and the
            // unsigned left operand makes `<<` modulo-2^64 (no signed
            // overflow UB) before the two's-complement cast back.
            int s = (int)((uint64_t)b.i & 63);
            return zz_int((int64_t)((uint64_t)a.i << (unsigned)s));
        }
        case ZZOP_SHR: {
            if (b.i < 0) {
                fprintf(stderr, "zz error: negative shift count for `>>`\n");
                exit(1);
            }
            // Arithmetic (sign-extending) right shift: the left operand
            // stays signed `int64_t` (shift operators promote — not
            // convert — their operands, so no unsigned conversion here).
            int s = (int)((uint64_t)b.i & 63);
            return zz_int(a.i >> s);
        }
        }
    }
    // float
    if ((a.tag == ZZ_FLOAT || a.tag == ZZ_INT) && (b.tag == ZZ_FLOAT || b.tag == ZZ_INT)) {
        double x = a.tag == ZZ_FLOAT ? a.f : (double)a.i;
        double y = b.tag == ZZ_FLOAT ? b.f : (double)b.i;
        switch (op) {
        case ZZOP_ADD:
            return zz_float(x + y);
        case ZZOP_SUB:
            return zz_float(x - y);
        case ZZOP_MUL:
            return zz_float(x * y);
        case ZZOP_DIV:
            return zz_float(x / y);
        case ZZOP_REM:
            return zz_float(fmod(x, y));
        case ZZOP_POW:
            return zz_float(dpow(x, y));
        case ZZOP_EQ:
            return zz_bool(x == y);
        case ZZOP_NE:
            return zz_bool(x != y);
        case ZZOP_LT:
            return zz_bool(x < y);
        case ZZOP_GT:
            return zz_bool(x > y);
        case ZZOP_LE:
            return zz_bool(x <= y);
        case ZZOP_GE:
            return zz_bool(x >= y);
        }
    }
    // string ops
    if ((a.tag == ZZ_STR || a.tag == ZZ_MUTABLE_STR) &&
        (b.tag == ZZ_STR || b.tag == ZZ_MUTABLE_STR)) {
        if (op == ZZOP_ADD) {
            // Mutable left operand: append in place (consume semantics).
            if (a.tag == ZZ_MUTABLE_STR) {
                zz_str_append_mut_str(&a, b);
                zz_release(&b);
                return a;
            }
            return zz_binop_cat(a, b);
        }
        int cmp = memcmp(zz_str_cptr(a.s), zz_str_cptr(b.s),
                         a.s->len < b.s->len ? a.s->len : b.s->len);
        // If common prefix matches, shorter string is "less than"
        if (cmp == 0 && a.s->len != b.s->len) {
            cmp = (a.s->len < b.s->len) ? -1 : 1;
        }
        switch (op) {
        case ZZOP_EQ:
            return zz_bool(a.s->len == b.s->len &&
                           memcmp(zz_str_cptr(a.s), zz_str_cptr(b.s), a.s->len) == 0);
        case ZZOP_NE:
            return zz_bool(!(a.s->len == b.s->len &&
                             memcmp(zz_str_cptr(a.s), zz_str_cptr(b.s), a.s->len) == 0));
        case ZZOP_LT:
            return zz_bool(cmp < 0);
        case ZZOP_GT:
            return zz_bool(cmp > 0);
        case ZZOP_LE:
            return zz_bool(cmp <= 0);
        case ZZOP_GE:
            return zz_bool(cmp >= 0);
        default:
            break;
        }
    }
    // array concat: [T] + [T] -> [T]. Elements are cloned into a fresh
    // independent buffer so neither input aliases the result (value
    // semantics — mutating one side never affects the other).
    if (a.tag == ZZ_ARRAY && b.tag == ZZ_ARRAY && op == ZZOP_ADD) {
        zz_value out = zz_array_new();
        for (size_t i = 0; i < a.arr->len; i++)
            zz_array_push(out.arr, zz_clone(a.arr->items[i]));
        for (size_t i = 0; i < b.arr->len; i++)
            zz_array_push(out.arr, zz_clone(b.arr->items[i]));
        return out;
    }
    // bool AND/OR handled by control flow in generated code; comparison
    // fallback:
    if (a.tag == ZZ_BOOL && b.tag == ZZ_BOOL) {
        switch (op) {
        case ZZOP_EQ:
            return zz_bool(a.b == b.b);
        case ZZOP_NE:
            return zz_bool(a.b != b.b);
        default:
            break;
        }
    }
    // JSON equality: compare the wrapped payloads (mirrors VM's Json == Json).
    if (a.tag == ZZ_JSON && b.tag == ZZ_JSON && a.payload && b.payload) {
        if (op == ZZOP_EQ || op == ZZOP_NE) {
            return zz_binop(op, *a.payload, *b.payload);
        }
    }
    // Deep equality for objects/dicts/arrays/options (e.g. struct `==`):
    // the VM compares every value via `PartialEq`; the paths above only
    // covered scalars. Mismatched types compare as unequal.
    if (op == ZZOP_EQ || op == ZZOP_NE) {
        int eq = zz_values_equal(a, b);
        return zz_bool(op == ZZOP_EQ ? eq : !eq);
    }
    // Arithmetic/ordering operations on object-tagged values (boxed enums,
    // structs) are not supported in ZZ. The VM rejects them; native must match.
    if ((op == ZZOP_ADD || op == ZZOP_SUB || op == ZZOP_MUL || op == ZZOP_DIV ||
         op == ZZOP_REM || op == ZZOP_LT || op == ZZOP_GT || op == ZZOP_LE ||
         op == ZZOP_GE || op == ZZOP_AND || op == ZZOP_OR ||
         op == ZZOP_XOR || op == ZZOP_SHL || op == ZZOP_SHR)
        && (a.tag == ZZ_OBJECT || b.tag == ZZ_OBJECT)) {
        fprintf(stderr, "zz error: operator is not supported for object types\n");
        exit(1);
    }
    return zz_unit();
}

// ---- funcs & calls ------------------------------------------------------
zz_value zz_call(zz_value fn, zz_value *args, size_t argc, int *err) {
    (void)fn; (void)args; (void)argc; (void)err;
    *err = 0;
    if (fn.tag == ZZ_NATIVE) {
        // The fn payload holds a slice table; find by arity later. For now
        // natives are dispatched via the generated switch in the codegen.
        *err = 2; // unsupported direct native call
        return zz_unit();
    }
    *err = 2;
    return zz_unit();
}

// ---- closures -----------------------------------------------------------
// A closure value is a ZZ_NATIVE whose payload points to a heap struct
// holding a generated `zz_dispatch_fn` pointer plus the captured
// environment (array of shared heap-cell pointers). Not refcounted;
// released as a no-op.
//
// Forward: executor task unit (full definition in the executor section
// below). Declared here because trampoline TLS lives alongside closure
// dispatch, ahead of the executor block.
typedef struct zz_task_st zz_task_t;
static __thread zz_task_frame *zz_current_frame = NULL;
static __thread zz_task_t *zz_current_task = NULL;
// Green suspend verdict for the running thread (see header).
static __thread int zz_suspend_verdict = 0;
// Synchronous-handoff nesting depth (direct worker handoff): each inline
// resume nests `zz_run_task` + closure + channel-op frames on this
// thread's C stack. Capped (see ZZ_HANDOFF_MAX_DEPTH) so waiter chains
// (A→B→C→…) degrade to queueing instead of growing the stack.
static __thread int zz_handoff_depth = 0;
// Helping nesting depth (blocking waits that run other tasks instead of
// parking — audit CRITICAL-1 fix). Capped (see ZZ_HELP_MAX_DEPTH) so
// pathological blocking-nesting depths degrade to parking instead of
// growing the C stack without bound.
static __thread int zz_help_depth = 0;

// Recursion-depth guard for AOT: per-thread count of active compiled
// frames. `zz_recursion_enter` returns nonzero when the limit is reached
// (caller traps); `zz_recursion_exit` decrements on frame exit via the
// cleanup-attribute guard emitted by `zz_lower`.
static __thread unsigned zz_recursion_depth = 0;

int zz_recursion_enter(void) {
    if (zz_recursion_depth >= 50000) return 1;
    zz_recursion_depth++;
    return 0;
}

void zz_recursion_exit(void) {
    if (zz_recursion_depth > 0) zz_recursion_depth--;
}

// cleanup-attribute endpoint for the recursion guard variable emitted by
// zz_lower: takes a void* (required by `cleanup`) and decrements depth.
void zz_recursion_exit_guard(void *p) {
    (void)p;
    zz_recursion_exit();
}

int zz_green_suspended(void) {
    return zz_suspend_verdict;
}

void zz_green_resumed(void) {
    zz_suspend_verdict = 0;
}

typedef struct {
    zz_dispatch_fn fn;
    size_t nenv;
    size_t refs;          // B1: closure refcount; creation = one owner share
    // Per-cell kind (`ZZ_CELL_VALUE`/`ZZ_CELL_RAW`) and byte size for RAW
    // cells. NULL when nenv == 0. Owned by the rep (copied at creation).
    unsigned char *cell_kind;
    size_t *cell_size;
    // B3 suspendable frame: the trampoline runs green closures with a
    // task frame so `recv`/`join` suspend instead of parking the thread.
    int is_green;
    // Fused-block discipline (B4-lite slab): `embedded` reps keep
    // kinds/sizes inside the same malloc block as the header (never freed
    // separately); `inline_vals` reps (spawn-dup built, worker-owned) also
    // store every cell inline — VALUE cells in the values section, RAW
    // bytes in the raw section — so the whole closure is one malloc/one
    // free. Adopted reps (call-site transfer) keep heap cells and only
    // embed the kinds/sizes.
    int embedded;
    int inline_vals;
    // Total heap block bytes (meaningful when embedded): drives the
    // size-classed block pool below (checkout reuses by class, checkin
    // returns by this size — no size recomputation on free).
    size_t block_size;
    void *env[];
} zz_closure_rep;

// Fused rep block layout: [header][env ptrs][kinds][sizes][inline values]
// [inline raw bytes]. One malloc per closure instead of 3 + per-cell
// mallocs — the spawn burst is allocator-bound (glibc malloc ~450ns/op
// under cross-thread free traffic; tcmalloc proved 4x), so halving
// allocator traffic is worth more than any queue tuning.
static size_t zz_rep_block_size(size_t nenv, size_t nval, size_t nraw) {
    size_t n = sizeof(zz_closure_rep) + nenv * sizeof(void *);
    n += nenv * sizeof(unsigned char);
    n = (n + 7) & ~(size_t)7;
    n += nenv * sizeof(size_t);
    n = (n + 15) & ~(size_t)15;
    n += nval * sizeof(zz_value);
    // Raw slots are 16-aligned (user struct captures may need it; the old
    // per-cell malloc guaranteed it) — the pre-scan, layout, and fill
    // below must use this same stride.
    n = (n + 15) & ~(size_t)15;
    n += nraw;
    return n;
}

// Split a fused block into its sections. Valid only for embedded reps;
// `nval` is the inline VALUE-cell count the block was sized with (known
// at build time from the kinds pre-scan).
static void zz_rep_block_layout(zz_closure_rep *rep, size_t nval,
                                unsigned char **kinds_out,
                                size_t **sizes_out, zz_value **vals_out,
                                char **raw_out) {
    char *p = (char *)rep + sizeof(zz_closure_rep) + rep->nenv * sizeof(void *);
    *kinds_out = (unsigned char *)p;
    p += rep->nenv * sizeof(unsigned char);
    p = (char *)(((uintptr_t)p + 7) & ~(uintptr_t)7);
    *sizes_out = (size_t *)p;
    p += rep->nenv * sizeof(size_t);
    p = (char *)(((uintptr_t)p + 15) & ~(uintptr_t)15);
    *vals_out = (zz_value *)p;
    p += nval * sizeof(zz_value);
    p = (char *)(((uintptr_t)p + 15) & ~(uintptr_t)15);
    *raw_out = p;
}

zz_value zz_closure_make(zz_dispatch_fn f) {
    zz_closure_rep *rep =
        (zz_closure_rep *)malloc(sizeof(zz_closure_rep));
    if (!rep) return zz_unit();
    rep->fn = f;
    rep->nenv = 0;
    rep->refs = 1;
    rep->cell_kind = NULL;
    rep->cell_size = NULL;
    rep->is_green = 0;
    rep->embedded = 0;
    rep->inline_vals = 0;
    rep->block_size = 0;
    zz_value v;
    v.tag = ZZ_NATIVE;
    v.payload = (zz_value *)rep;
    return v;
}

zz_value zz_closure_make_ex(zz_dispatch_fn f, void **cells, size_t nenv) {
    return zz_closure_make_ex_typed(f, cells, NULL, NULL, nenv);
}

// Adapter: call a plain ZZ function through the closure dispatch
// convention. The target lives in env[0] (see `zz_func_of_static`).
// Function-pointer ↔ data-pointer conversion is implementation-defined
// but universal on the supported targets (required by POSIX dlsym).
static zz_value zz_static_thunk(zz_value *args, size_t argc, void **env, size_t nenv) {
    (void)nenv;
    zz_native_fn f = (zz_native_fn)(env[0]);
    // Named functions own (and release) every heap argument they receive —
    // direct call sites always pass a retained share. First-class call
    // sites hand the thunk *borrowed* values (generated closure-call
    // temporaries, runtime callbacks over array elements), so clone each
    // argument here; the callee's `cleanup(zz_release)` consumes them.
    zz_value owned[argc ? argc : 1];
    for (size_t i = 0; i < argc; i++) owned[i] = zz_clone(args[i]);
    return f(owned, argc);
}

zz_value zz_func_of_static(zz_native_fn f) {
    void **slot = (void **)malloc(sizeof(void *));
    if (!slot) return zz_unit();
    slot[0] = (void *)f;
    static const unsigned char kinds[1] = { ZZ_CELL_RAW };
    static const size_t sizes[1] = { sizeof(void *) };
    return zz_closure_make_ex_typed(zz_static_thunk, slot, kinds, sizes, 1);
}

// Impl methods take `self` separately from the args array. Box them as
// first-class values (`f := Box.show__inner`) so decorators and higher-order
// calls can receive them. The thunk extracts self = args[0] and passes
// args[1..] as the method's arg array.
static zz_value zz_method_thunk(zz_value *args, size_t argc, void **env, size_t nenv) {
    (void)nenv;
    zz_value_method_fn f = (zz_value_method_fn)(env[0]);
    if (argc > 0) {
        // `args[0]` is the receiver the method body writes back through
        // (owned by the caller). Explicit arguments follow the same
        // ownership contract as plain named functions: the callee releases
        // them, so hand it retained shares even though the call-site temp
        // is borrowed.
        for (size_t i = 1; i < argc; i++) args[i] = zz_clone(args[i]);
        return f(&args[0], argc > 1 ? &args[1] : NULL, argc > 1 ? argc - 1 : 0);
    }
    return zz_unit();
}

zz_value zz_func_of_static_method(zz_value_method_fn f) {
    void **slot = (void **)malloc(sizeof(void *));
    if (!slot) return zz_unit();
    slot[0] = (void *)f;
    static const unsigned char kinds[1] = { ZZ_CELL_RAW };
    static const size_t sizes[1] = { sizeof(void *) };
    return zz_closure_make_ex_typed(zz_method_thunk, slot, kinds, sizes, 1);
}

zz_value zz_closure_make_ex_typed(
    zz_dispatch_fn f,
    void **cells,
    const unsigned char *kinds,
    const size_t *sizes,
    size_t nenv)
{
    // Adopted cells (call-site transfer): VALUE cell pointers stay heap
    // (the caller keeps no reference — generated code never frees _cap
    // cells), kinds/sizes ride inline. One malloc total.
    size_t total = zz_rep_block_size(nenv, 0, 0);
    zz_closure_rep *rep = (zz_closure_rep *)malloc(total);
    if (!rep) return zz_unit();
    rep->fn = f;
    rep->nenv = nenv;
    rep->refs = 1;
    rep->is_green = 0;
    rep->embedded = 1;
    rep->inline_vals = 0;
    rep->block_size = total;
    if (nenv) {
        unsigned char *rk;
        size_t *rs;
        zz_value *rv;
        char *rr;
        zz_rep_block_layout(rep, 0, &rk, &rs, &rv, &rr);
        (void)rv;
        (void)rr;
        rep->cell_kind = rk;
        rep->cell_size = rs;
        for (size_t i = 0; i < nenv; i++) {
            rep->cell_kind[i] = kinds ? kinds[i] : ZZ_CELL_VALUE;
            rep->cell_size[i] =
                sizes ? sizes[i] : sizeof(zz_value);
        }
        for (size_t i = 0; i < nenv; i++) {
            // Never adopt a NULL cell: a closure that later reads a NULL
            // captured cell dereferences NULL and segfaults (#645). When the
            // source cell is NULL, allocate a valid cell holding zz_unit()
            // — the closure takes ownership (freed in zz_closure_release_rep),
            // matching the call-site-transfer design.
            if (cells[i]) {
                rep->env[i] = cells[i];
            } else {
                rep->env[i] = malloc(sizeof(zz_value));
                if (!rep->env[i]) {
                    // B5: fail closed. Free the replacement cells already
                    // allocated for earlier NULL sources, drop the rep, and
                    // return the null-payload OOM closure (same convention
                    // as zz_closure_make). Never leave rep with a NULL cell
                    // that dispatch would dereference.
                    for (size_t j = 0; j < i; j++)
                        if (!cells[j]) free(rep->env[j]);
                    free(rep);
                    return zz_unit();
                }
                *(zz_value *)rep->env[i] = zz_unit();
            }
        }
    } else {
        rep->cell_kind = NULL;
        rep->cell_size = NULL;
    }
    zz_value v;
    v.tag = ZZ_NATIVE;
    v.payload = (zz_value *)rep;
    return v;
}

zz_dispatch_fn zz_closure_target(zz_value v) {
    if (v.tag != ZZ_NATIVE || !v.payload) return NULL;
    return ((zz_closure_rep *)(void *)v.payload)->fn;
}

void zz_closure_set_green(zz_value v) {
    if (v.tag != ZZ_NATIVE || !v.payload) return;
    ((zz_closure_rep *)(void *)v.payload)->is_green = 1;
}

int zz_closure_is_green(zz_value v) {
    if (v.tag != ZZ_NATIVE || !v.payload) return 0;
    return ((zz_closure_rep *)(void *)v.payload)->is_green;
}

zz_value zz_closure_make_green(zz_dispatch_fn f) {
    zz_value v = zz_closure_make(f);
    zz_closure_set_green(v);
    return v;
}

zz_value zz_closure_make_ex_typed_green(
    zz_dispatch_fn f,
    void **cells,
    const unsigned char *kinds,
    const size_t *sizes,
    size_t nenv)
{
    zz_value v = zz_closure_make_ex_typed(f, cells, kinds, sizes, nenv);
    zz_closure_set_green(v);
    return v;
}

// Release a closure value's rep: VALUE cells release their duplicated
// values, RAW cells are plain bytes, then the kinds/sizes arrays and the
// rep itself are freed. The old pthread-per-task path leaked all of this
// per spawn (the whole spawn context went unfreed); the M:N executor
// frees it here after each run.
// Pooled inline blocks rejoin the rep-block pool instead of freeing
// (forward: pool block lives below with the dup path).
static void zz_rep_block_checkin(void *block, size_t size);
// B1: release the rep's cells and the block itself. Caller must have
// already established this is the last owner (refs reached 0). Nulls nothing
// — value-param callers (executor) do not use the value after release.
static void zz_closure_rep_teardown(zz_closure_rep *rep) {
    for (size_t i = 0; i < rep->nenv; i++) {
        if (!rep->env[i]) continue;
        unsigned char kind = ZZ_CELL_VALUE;
        if (rep->cell_kind) kind = rep->cell_kind[i];
        if (kind == ZZ_CELL_VALUE) {
            zz_value cellval = *(zz_value *)rep->env[i];
            zz_release(&cellval);
        }
        // Inline cells (fused spawn-dup reps) die with the block; adopted
        // heap cells (call-site transfer, legacy reps) are freed here.
        if (!rep->inline_vals) free(rep->env[i]);
    }
    // Embedded kinds/sizes ride inside the block; legacy reps free them.
    // Pooled inline blocks (spawn-dup built) rejoin their size class;
    // everything else frees normally.
    if (rep->inline_vals && rep->block_size > 0) {
        zz_rep_block_checkin(rep, rep->block_size);
    } else {
        if (!rep->embedded) {
            free(rep->cell_kind);
            free(rep->cell_size);
        }
        free(rep);
    }
}

// B1: drop one owner share of a closure rep; teardown + free at refs==0.
// NULL payload (OOM closure) is a no-op. Used by the executor's direct
// release sites (each task owns exactly one share, dropped once).
static void zz_closure_release_rep(zz_value v) {
    if (v.tag != ZZ_NATIVE || !v.payload) return;
    zz_closure_rep *rep = (zz_closure_rep *)(void *)v.payload;
    if (__atomic_sub_fetch(&rep->refs, 1, __ATOMIC_ACQ_REL) != 0) return;
    zz_closure_rep_teardown(rep);
}

// B1: pointer-taking release that also nulls the slot, for use by the
// refcount switches (core.h) and anywhere the caller must not keep a
// dangling payload after the last share is dropped.
void zz_closure_release(zz_value *v) {
    if (v->tag != ZZ_NATIVE || !v->payload) return;
    zz_closure_rep *rep = (zz_closure_rep *)(void *)v->payload;
    // Only the last owner teardowns; non-last owners keep their valid share.
    if (__atomic_sub_fetch(&rep->refs, 1, __ATOMIC_ACQ_REL) != 0) return;
    zz_closure_rep_teardown(rep);
    v->payload = NULL;
}

// B1: bump the rep refcount (acquire one owner share). NULL payload is a
// no-op.
void zz_closure_retain(zz_value v) {
    if (v.tag != ZZ_NATIVE || !v.payload) return;
    zz_closure_rep *rep = (zz_closure_rep *)(void *)v.payload;
    __atomic_add_fetch(&rep->refs, 1, __ATOMIC_RELAXED);
}

void **zz_closure_env(zz_value v, size_t *nenv) {
    if (v.tag != ZZ_NATIVE || !v.payload) {
        if (nenv) *nenv = 0;
        return NULL;
    }
    zz_closure_rep *rep = (zz_closure_rep *)(void *)v.payload;
    if (nenv) *nenv = rep->nenv;
    return rep->nenv ? rep->env : NULL;
}

zz_value zz_call_closure_raw(zz_value f, zz_value *args, size_t argc) {
    zz_dispatch_fn fn = zz_closure_target(f);
    if (!fn) return zz_unit();
    size_t nenv = 0;
    void **env = zz_closure_env(f, &nenv);
    return fn(args, argc, env, nenv);
}

zz_value zz_call_closure(zz_value f, zz_value *args, size_t argc) {
    // Sync-call hygiene: a green closure invoked outside the trampoline
    // (first-class calls, map/filter callbacks) must see a NULL frame so
    // its prologue takes the stack-frame + thread-park path. A stale
    // task frame here would corrupt the owning task's resume state.
    zz_task_frame *saved_fr = zz_current_frame;
    zz_task_t *saved_task = zz_current_task;
    zz_current_frame = NULL;
    zz_current_task = NULL;
    zz_value r = zz_call_closure_raw(f, args, argc);
    zz_current_frame = saved_fr;
    zz_current_task = saved_task;
    return r;
}

// ---- green frames (B3 suspendable state) --------------------------------
void zz_task_frame_init(zz_task_frame *fr) {
    fr->cells = NULL;
    fr->cell_kind = NULL;
    fr->cell_size = NULL;
    fr->ncells = 0;
    fr->owns_cells = 0;
    fr->is_task = 0;
    fr->resume = 0;
    fr->value = zz_unit();
    fr->has_value = 0;
}

zz_task_frame *zz_green_frame(void) {
    return zz_current_frame;
}

void zz_green_frame_set(zz_task_frame *fr) {
    zz_current_frame = fr;
}

// B4 pool: heap frames check out of a thread-local free-list (capped —
// overflow frees) instead of hitting malloc per green spawn.
#define ZZ_FRAME_POOL_CAP 64
static __thread zz_task_frame *zz_frame_pool = NULL;
static __thread size_t zz_frame_pool_n = 0;

zz_task_frame *zz_frame_new(void) {
    zz_task_frame *fr = zz_frame_pool;
    if (fr) {
        zz_frame_pool = *(zz_task_frame **)fr; // next link in slot 0
        zz_frame_pool_n--;
    } else {
        fr = (zz_task_frame *)malloc(sizeof(zz_task_frame));
        if (!fr) {
            fprintf(stderr, "zz: out of memory (task frame)\n");
            exit(1);
        }
    }
    zz_task_frame_init(fr);
    return fr;
}

// Cleanup for sync (stack-backed) green frames: runs at scope exit via
// `__attribute__((cleanup))`, including early `return`s. Frees cell
// CONTENTS (heap cells) but never the arrays (caller stack) or the
// struct. Task frames never take this path (trampoline frees them via
// `zz_frame_free` on completion; suspend-returns keep them alive).
// Non-static: invoked from generated code (separate TU) via the
// cleanup attribute on sync-frame storage.
void zz_sync_frame_cleanup(zz_task_frame *fr) {
    if (!fr || fr->is_task) return;
    if (fr->cells) {
        for (size_t i = 0; i < fr->ncells; i++) {
            if (!fr->cells[i]) continue;
            unsigned char kind = ZZ_CELL_VALUE;
            if (fr->cell_kind) kind = fr->cell_kind[i];
            if (kind == ZZ_CELL_VALUE) {
                zz_value cellval = *(zz_value *)fr->cells[i];
                zz_release(&cellval);
            }
            free(fr->cells[i]);
            fr->cells[i] = NULL;
        }
    }
}

void zz_frame_free(zz_task_frame *fr) {
    if (!fr) return;
    // Release cell contents: VALUE cells release their values, RAW cells
    // are plain bytes. Mirrors zz_closure_release_rep discipline.
    if (fr->cells) {
        for (size_t i = 0; i < fr->ncells; i++) {
            if (!fr->cells[i]) continue;
            unsigned char kind = ZZ_CELL_VALUE;
            if (fr->cell_kind) kind = fr->cell_kind[i];
            if (kind == ZZ_CELL_VALUE) {
                zz_value cellval = *(zz_value *)fr->cells[i];
                zz_release(&cellval);
            }
            free(fr->cells[i]);
        }
    }
    if (fr->owns_cells) {
        free(fr->cells);
        free(fr->cell_kind);
        free(fr->cell_size);
    }
    fr->cells = NULL;
    fr->cell_kind = NULL;
    fr->cell_size = NULL;
    fr->ncells = 0;
    fr->owns_cells = 0;
    // Sync (stack-backed) frames vanish with the call — only heap task
    // frames return to the pool. `is_task` marks heap ownership here:
    // task frames are always heap (zz_frame_new), sync frames stack.
    if (fr->is_task && zz_frame_pool_n < ZZ_FRAME_POOL_CAP) {
        *(zz_task_frame **)fr = zz_frame_pool;
        zz_frame_pool = fr;
        zz_frame_pool_n++;
        return;
    }
    if (fr->is_task) {
        free(fr);
    }
}

// Forward: renders a printed `.err` as a readable, hinted diagnostic and
// aborts. Defined here — after the socket include block — for isatty/fileno.
static void zz_throw_printed_err(const zz_value *payload);

zz_value zz_dbg(zz_value v, int *err) {
    (void)err;
    // Debug path: preserves explicit `.some(v)` / `.none` wrappers,
    // unlike interpolation / println / str() which unwrap for display.
    char *s = zz_value_to_string(&v);
    fprintf(stderr, "[dbg] %s\n", s);
    fflush(stderr);
    free(s);
    return zz_clone(v);
}

// ---- test assertions (bare + std.test.* spellings) -----------------------
// VM parity: success returns unit; failure aborts with `error:` on
// stderr + exit 1 (the VM raises EvalError, which the CLI renders the
// same way). Messages intentionally contain `error` so error-fixture
// parity checks (`stderr contains "error"`) hold on both engines.
zz_value zz_assert(zz_value v, int *err) {
    (void)err;
    if (v.tag == ZZ_BOOL && v.b) return zz_unit();
    if (v.tag != ZZ_BOOL) {
        char *got = zz_value_to_string(&v);
        fprintf(stderr, "error: `assert` expects `bool`, found `%s`\n", got);
        free(got);
    } else {
        fprintf(stderr, "error: Assertion failed: expected true\n");
    }
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_eq(zz_value a, zz_value b, int *err) {
    (void)err;
    zz_value eq = zz_binop(ZZOP_EQ, zz_clone(a), zz_clone(b));
    int ok = zz_truthy(eq);
    zz_release(&eq);
    if (ok) return zz_unit();
    char *ls = zz_value_to_string(&a);
    char *rs = zz_value_to_string(&b);
    fprintf(stderr, "error: Assertion Failed: Expected equality\n- Left:  %s\n+ Right: %s\n", ls, rs);
    free(ls);
    free(rs);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_ne(zz_value a, zz_value b, int *err) {
    (void)err;
    zz_value eq = zz_binop(ZZOP_EQ, zz_clone(a), zz_clone(b));
    int ok = !zz_truthy(eq);
    zz_release(&eq);
    if (ok) return zz_unit();
    char *ls = zz_value_to_string(&a);
    fprintf(stderr, "error: Assertion Failed: Expected inequality but both were equal\n  Value: %s\n", ls);
    free(ls);
    fflush(stderr);
    exit(1);
}

static double zz_assert_num(zz_value v, int *bad) {
    if (v.tag == ZZ_INT) return (double)v.i;
    if (v.tag == ZZ_FLOAT) return v.f;
    *bad = 1;
    return 0.0;
}

zz_value zz_assert_approx_eq(zz_value a, zz_value b, zz_value eps, int *err) {
    (void)err;
    int bad = 0;
    double x = zz_assert_num(a, &bad);
    double y = zz_assert_num(b, &bad);
    double e = zz_assert_num(eps, &bad);
    if (bad || e < 0.0) {
        fprintf(stderr, "error: `assert_approx_eq` expects numeric (left, right, epsilon >= 0)\n");
        fflush(stderr);
        exit(1);
    }
    double d = x - y;
    if (d < 0) d = -d;
    if (d <= e) return zz_unit();
    fprintf(stderr, "error: Assertion Failed: Expected approx equality within epsilon %g\n- Left:  %g\n+ Right: %g\n", e, x, y);
    fflush(stderr);
    exit(1);
}

zz_value zz_fail(zz_value v, int *err) {
    (void)err;
    char *s = zz_value_to_string(&v);
    // Panic inside a task: return an error result so task.join surfaces it
    // as .err (VM parity). VM formats panic as "fail: <message>"; match it.
    // Do NOT print to stderr here — the VM doesn't; stderr is only for
    // top-level panics that exit the process.
    if (zz_current_task) {
        size_t s_len = strlen(s);
        char *fail_s = malloc(s_len + 7);
        if (!fail_s) {
            free(s);
            fprintf(stderr, "zz: out of memory\n");
            exit(1);
        }
        memcpy(fail_s, "fail: ", 6);
        memcpy(fail_s + 6, s, s_len);
        fail_s[s_len + 6] = '\0';
        zz_value err_val = zz_variant_err(zz_str_new(fail_s, s_len + 6));
        free(s);
        free(fail_s);
        return err_val;
    }
    fprintf(stderr, "error: fail: %s\n", s);
    fflush(stderr);
    free(s);
    exit(1);
}

// Raw failure for the pure-ZZ assert bodies: message verbatim, no
// `fail: ` prefix (VM: `EvalError::new(msg)`). Same task/top-level split
// as zz_fail: inside a task the join sees `.err(<msg>)` raw, top-level
// prints `error: <msg>` and exits 1.
zz_value zz_fail_raw(zz_value v, int *err) {
    (void)err;
    char *s = zz_value_to_string(&v);
    if (zz_current_task) {
        zz_value err_val = zz_variant_err(zz_str_new(s, strlen(s)));
        free(s);
        return err_val;
    }
    fprintf(stderr, "error: %s\n", s);
    fflush(stderr);
    free(s);
    exit(1);
}

// ---- std.test pro assertions (P1) --------------------------------------
// Byte-identical semantics + messages to `natives/assert`. All failures
// print `error:` prefix + exit 1 (VM raises EvalError rendered the same).
// `s->len` is bytes; contains/starts/ends use byte comparison matching
// Rust `str::contains/starts_with/ends_with`. Length uses char count via
// `zz_str_char_len` matching `str.length` / VM `chars().count()`.

zz_value zz_assert_contains(zz_value hay, zz_value needle, int *err) {
    (void)err;
    if (hay.tag != ZZ_STR || needle.tag != ZZ_STR || !hay.s || !needle.s) {
        char *hs = zz_value_to_string(&hay);
        char *ns = zz_value_to_string(&needle);
        fprintf(stderr, "error: `assert_contains` expects `str` (haystack, needle), got (%s, %s)\n", hs, ns);
        free(hs);
        free(ns);
        fflush(stderr);
        exit(1);
    }
    const char *h = zz_str_cptr(hay.s);
    size_t hlen = hay.s->len;
    const char *n = zz_str_cptr(needle.s);
    size_t nlen = needle.s->len;
    int found = 0;
    if (nlen == 0) {
        found = 1;
    } else if (nlen <= hlen) {
        for (size_t i = 0; i + nlen <= hlen; i++) {
            if (memcmp(h + i, n, nlen) == 0) { found = 1; break; }
        }
    }
    if (found) return zz_unit();
    char *hs = zz_value_to_string(&hay);
    char *ns = zz_value_to_string(&needle);
    fprintf(stderr, "error: Assertion Failed: Expected \"%s\" to contain \"%s\"\n", hs, ns);
    free(hs);
    free(ns);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_starts_with(zz_value s, zz_value prefix, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || prefix.tag != ZZ_STR || !s.s || !prefix.s) {
        char *ss = zz_value_to_string(&s);
        char *ps = zz_value_to_string(&prefix);
        fprintf(stderr, "error: `assert_starts_with` expects `str` (s, prefix), got (%s, %s)\n", ss, ps);
        free(ss);
        free(ps);
        fflush(stderr);
        exit(1);
    }
    int ok = prefix.s->len <= s.s->len &&
        memcmp(zz_str_cptr(s.s), zz_str_cptr(prefix.s), prefix.s->len) == 0;
    if (ok) return zz_unit();
    char *ss = zz_value_to_string(&s);
    char *ps = zz_value_to_string(&prefix);
    fprintf(stderr, "error: Assertion Failed: Expected \"%s\" to start with \"%s\"\n", ss, ps);
    free(ss);
    free(ps);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_ends_with(zz_value s, zz_value suffix, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || suffix.tag != ZZ_STR || !s.s || !suffix.s) {
        char *ss = zz_value_to_string(&s);
        char *xs = zz_value_to_string(&suffix);
        fprintf(stderr, "error: `assert_ends_with` expects `str` (s, suffix), got (%s, %s)\n", ss, xs);
        free(ss);
        free(xs);
        fflush(stderr);
        exit(1);
    }
    int ok = suffix.s->len <= s.s->len &&
        memcmp(zz_str_cptr(s.s) + s.s->len - suffix.s->len, zz_str_cptr(suffix.s), suffix.s->len) == 0;
    if (ok) return zz_unit();
    char *ss = zz_value_to_string(&s);
    char *xs = zz_value_to_string(&suffix);
    fprintf(stderr, "error: Assertion Failed: Expected \"%s\" to end with \"%s\"\n", ss, xs);
    free(ss);
    free(xs);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_len(zz_value v, zz_value n, int *err) {
    (void)err;
    if (n.tag != ZZ_INT) {
        char *ns = zz_value_to_string(&n);
        fprintf(stderr, "error: `assert_len` expects `int` for n, got %s\n", ns);
        free(ns);
        fflush(stderr);
        exit(1);
    }
    if (n.i < 0) {
        fprintf(stderr, "error: `assert_len` expects n >= 0\n");
        fflush(stderr);
        exit(1);
    }
    int64_t got = -1;
    if (v.tag == ZZ_ARRAY && v.arr) got = (int64_t)v.arr->len;
    else if (v.tag == ZZ_STR && v.s) got = (int64_t)zz_str_char_len(v.s);
    else if (v.tag == ZZ_DICT && v.dict) got = (int64_t)v.dict->len;
    else if (v.tag == ZZ_BYTES) got = (int64_t)(v.bytes ? v.bytes->len : 0);
    if (got < 0) {
        char *vs = zz_value_to_string(&v);
        fprintf(stderr, "error: `assert_len` expects array/str/dict/bytes, got %s\n", vs);
        free(vs);
        fflush(stderr);
        exit(1);
    }
    if (got == n.i) return zz_unit();
    fprintf(stderr, "error: Assertion Failed: Expected length %lld, got %lld\n", (long long)n.i, (long long)got);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_gt(zz_value a, zz_value b, int *err) {
    (void)err;
    int bad = 0;
    double x = zz_assert_num(a, &bad);
    double y = zz_assert_num(b, &bad);
    if (bad) {
        fprintf(stderr, "error: `assert_gt` expects numeric (left, right)\n");
        fflush(stderr);
        exit(1);
    }
    if (x > y) return zz_unit();
    fprintf(stderr, "error: Assertion Failed: Expected %g > %g\n", x, y);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_lt(zz_value a, zz_value b, int *err) {
    (void)err;
    int bad = 0;
    double x = zz_assert_num(a, &bad);
    double y = zz_assert_num(b, &bad);
    if (bad) {
        fprintf(stderr, "error: `assert_lt` expects numeric (left, right)\n");
        fflush(stderr);
        exit(1);
    }
    if (x < y) return zz_unit();
    fprintf(stderr, "error: Assertion Failed: Expected %g < %g\n", x, y);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_is_some(zz_value v, int *err) {
    (void)err;
    if (v.tag == ZZ_OPTION_SOME) return zz_unit();
    if (v.tag == ZZ_OPTION_NONE) {
        fprintf(stderr, "error: Assertion Failed: Expected Some, got none\n");
        fflush(stderr);
        exit(1);
    }
    char *vs = zz_value_to_string(&v);
    fprintf(stderr, "error: `assert_is_some` expects `option`, got %s\n", vs);
    free(vs);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_is_none(zz_value v, int *err) {
    (void)err;
    if (v.tag == ZZ_OPTION_NONE) return zz_unit();
    if (v.tag == ZZ_OPTION_SOME) {
        char *vs = zz_value_to_string(&v);
        fprintf(stderr, "error: Assertion Failed: Expected none, got %s\n", vs);
        free(vs);
        fflush(stderr);
        exit(1);
    }
    char *vs = zz_value_to_string(&v);
    fprintf(stderr, "error: `assert_is_none` expects `option`, got %s\n", vs);
    free(vs);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_is_ok(zz_value v, int *err) {
    (void)err;
    if (v.tag == ZZ_RESULT_OK) return zz_unit();
    if (v.tag == ZZ_RESULT_ERR) {
        char *vs = zz_value_to_string(&v);
        fprintf(stderr, "error: Assertion Failed: Expected ok, got %s\n", vs);
        free(vs);
        fflush(stderr);
        exit(1);
    }
    char *vs = zz_value_to_string(&v);
    fprintf(stderr, "error: `assert_is_ok` expects `result`, got %s\n", vs);
    free(vs);
    fflush(stderr);
    exit(1);
}

zz_value zz_assert_is_err(zz_value v, int *err) {
    (void)err;
    if (v.tag == ZZ_RESULT_ERR) return zz_unit();
    if (v.tag == ZZ_RESULT_OK) {
        char *vs = zz_value_to_string(&v);
        fprintf(stderr, "error: Assertion Failed: Expected err, got %s\n", vs);
        free(vs);
        fflush(stderr);
        exit(1);
    }
    char *vs = zz_value_to_string(&v);
    fprintf(stderr, "error: `assert_is_err` expects `result`, got %s\n", vs);
    free(vs);
    fflush(stderr);
    exit(1);
}

/// `__zz_io_stdout_write(s)` — raw, unbuffered write of the UTF-8 bytes of
/// `s` to stdout, looping on partial writes. Portable: POSIX `write(1, ..)`
/// on Unix, `WriteFile(GetStdHandle(STD_OUTPUT_HANDLE), ..)` on Windows.
/// On a legacy Windows console (output code page != UTF-8) the bytes are
/// widened and sent through `WriteConsoleW`, mirroring Rust std's stdout so
/// VM and AOT render non-ASCII identically.
#if defined(ZZ_OS_WINDOWS)
#include <windows.h>
#endif
#if !defined(ZZ_OS_WINDOWS)
#include <unistd.h>
#endif
#include <stdlib.h>
#include <string.h>

#if defined(ZZ_OS_WINDOWS)
static int zz_stdout_write_console_utf8(HANDLE h, const char *p, size_t len) {
    WCHAR wbuf[4096];
    size_t off = 0;
    while (off < len) {
        size_t n = len - off;
        if (n > 4096) {
            n = 4096;
            // Do not split a multi-byte UTF-8 sequence at the chunk edge.
            while (n > 0 && ((unsigned char)p[off + n] & 0xC0) == 0x80) n--;
            if (n == 0) n = 4096; // malformed input: let conversion report it
        }
        int wlen = MultiByteToWideChar(
            CP_UTF8, MB_ERR_INVALID_CHARS, p + off, (int)n, wbuf,
            (int)(sizeof wbuf / sizeof wbuf[0]));
        if (wlen <= 0) return -1;
        size_t woff = 0;
        while (woff < (size_t)wlen) {
            DWORD wn = 0;
            if (!WriteConsoleW(h, wbuf + woff, (DWORD)(wlen - woff), &wn, NULL)) {
                return -1;
            }
            if (wn == 0) return -1;
            woff += (size_t)wn;
        }
        off += n;
    }
    return 0;
}
#endif

zz_value zz_io_stdout_write(zz_value s, int *err) {
    const char *p = zz_str_cptr(s.s);
    size_t len = s.s->len;
    size_t written = 0;
#if defined(ZZ_OS_WINDOWS)
    HANDLE h = GetStdHandle(STD_OUTPUT_HANDLE);
    DWORD console_mode = 0;
    if (GetConsoleMode(h, &console_mode) && GetConsoleOutputCP() != CP_UTF8) {
        if (zz_stdout_write_console_utf8(h, p, len) != 0) {
            *err = 1;
            return zz_unit();
        }
        return zz_unit();
    }
    while (written < len) {
        DWORD n = 0;
        if (!WriteFile(
                h,
                p + written,
                (DWORD)(len - written),
                &n,
                NULL)) {
            *err = 1;
            return zz_unit();
        }
        if (n == 0) {
            break; // avoid spinning on zero progress
        }
        written += (size_t)n;
    }
#else
    while (written < len) {
        ssize_t n = write(1, p + written, len - written);
        if (n < 0) {
            *err = 1;
            return zz_unit();
        }
        if (n == 0) {
            break;
        }
        written += (size_t)n;
    }
#endif
    return zz_unit();
}

/// `__zz_io_stdout_flush()` — flush the stdout buffer.
zz_value zz_io_stdout_flush(zz_value unit, int *err) {
    (void)unit;
#if defined(ZZ_OS_WINDOWS)
    FlushFileBuffers(GetStdHandle(STD_OUTPUT_HANDLE));
#else
    fflush(stdout);
#endif
    (void)err;
    return zz_unit();
}

/// `__zz_io_stdin_read_line()` — read one line from stdin with a dynamic
/// buffer (no truncation), stripping trailing `\n` and `\r\n`.
///
/// `Ok(line)` on success, `Err("eof")` on EOF, `Err("io")` on read error.
///
/// Reads in chunks, so bytes after the first newline belong to the next
/// call: they are kept in a process-wide pending buffer (guarded by a
/// mutex, matching Rust stdin's shared reader in the VM).
static char *zz_stdin_pending = NULL;
static size_t zz_stdin_pending_len = 0;
static size_t zz_stdin_pending_off = 0;
static zz_mtx_t zz_stdin_mu = ZZ_MTX_INIT;

static zz_value zz_io_stdin_read_line_locked(int *err) {
    // Growable buffer: start small, double as needed. No fixed 1024 cap.
    size_t cap = 256;
    size_t len = 0;
    bool hit_eof = false;
    bool have_line = false;
    char *buf = malloc(cap);
    if (!buf) {
        *err = 1;
        return zz_variant_err(zz_str_static("io"));
    }
    // Drain bytes over-read by an earlier call, stopping at the first newline.
    if (zz_stdin_pending_off < zz_stdin_pending_len) {
        char *start = zz_stdin_pending + zz_stdin_pending_off;
        size_t avail = zz_stdin_pending_len - zz_stdin_pending_off;
        char *nl = memchr(start, '\n', avail);
        size_t take = nl ? (size_t)(nl - start) + 1 : avail;
        if (take + 1 > cap) {
            char *nb = realloc(buf, take + 1);
            if (!nb) {
                free(buf);
                *err = 1;
                return zz_variant_err(zz_str_static("io"));
            }
            buf = nb;
            cap = take + 1;
        }
        memcpy(buf, start, take);
        len = take;
        zz_stdin_pending_off += take;
        if (zz_stdin_pending_off >= zz_stdin_pending_len) {
            free(zz_stdin_pending);
            zz_stdin_pending = NULL;
            zz_stdin_pending_len = 0;
            zz_stdin_pending_off = 0;
        }
        have_line = nl != NULL;
    }
    while (!have_line) {
        char chunk[4096];
        size_t n;
#if defined(ZZ_OS_WINDOWS)
        HANDLE h = GetStdHandle(STD_INPUT_HANDLE);
        DWORD rd = 0;
        if (!ReadFile(h, chunk, (DWORD)sizeof chunk, &rd, NULL)) {
            free(buf);
            *err = 1;
            return zz_variant_err(zz_str_static("io"));
        }
        n = (size_t)rd;
#else
        ssize_t rn = read(0, chunk, sizeof chunk);
        if (rn < 0) {
            free(buf);
            *err = 1;
            return zz_variant_err(zz_str_static("io"));
        }
        n = (size_t)rn;
#endif
        if (n == 0) {
            hit_eof = true;
            break;
        }
        char *nl = memchr(chunk, '\n', n);
        size_t take = nl ? (size_t)(nl - chunk) + 1 : n;
        if (len + take + 1 > cap) {
            size_t ncap = cap;
            while (len + take + 1 > ncap) ncap *= 2;
            char *nb = realloc(buf, ncap);
            if (!nb) {
                free(buf);
                *err = 1;
                return zz_variant_err(zz_str_static("io"));
            }
            buf = nb;
            cap = ncap;
        }
        memcpy(buf + len, chunk, take);
        len += take;
        if (nl) {
            size_t rest = n - take;
            if (rest > 0) {
                char *pend = malloc(rest);
                if (!pend) {
                    free(buf);
                    *err = 1;
                    return zz_variant_err(zz_str_static("io"));
                }
                memcpy(pend, chunk + take, rest);
                zz_stdin_pending = pend;
                zz_stdin_pending_len = rest;
                zz_stdin_pending_off = 0;
            }
            break;
        }
    }
    buf[len] = '\0';
    bool had_data = len > 0;
    // Strip trailing \n and \r\n (and lone \r).
    while (len > 0 && (buf[len - 1] == '\n' || buf[len - 1] == '\r')) {
        buf[--len] = '\0';
    }
    // EOF with no data read → Err("eof"). EOF after reading data → Ok("").
    if (hit_eof && !had_data) {
        free(buf);
        return zz_variant_err(zz_str_static("eof"));
    }
    zz_value out = zz_str_new(buf, len);
    free(buf);
    return zz_variant_ok(out);
}

zz_value zz_io_stdin_read_line(zz_value unit, int *err) {
    (void)unit;
    zz_mtx_lock(&zz_stdin_mu);
    zz_value v = zz_io_stdin_read_line_locked(err);
    zz_mtx_unlock(&zz_stdin_mu);
    return v;
}

/// `__zz_io_format(v)` — render a value for display: unwrap `.ok`/`.some`,
/// print bare `.none` as `none`, throw on bare `.err`, error on functions.
zz_value zz_io_format(zz_value v, int *err) {
    (void)err;
    for (;;) {
        if (v.tag == ZZ_RESULT_OK && v.payload) {
            v = *v.payload;
        } else if (v.tag == ZZ_OPTION_SOME && v.payload) {
            v = *v.payload;
        } else {
            break;
        }
    }
    if (v.tag == ZZ_OPTION_NONE) {
        return zz_str_static("none");
    }
    if (v.tag == ZZ_RESULT_ERR && v.payload) {
        zz_throw_printed_err(v.payload);
        return zz_str_static(""); // unreachable: zz_throw_printed_err exits
    }
    if (v.tag == ZZ_NATIVE || v.tag == ZZ_FUNC) {
        // zz_call_native1 ignores *err, so abort directly like the old print
        // path did (the checker rejects static function values already).
        fprintf(stderr, "error: cannot format function value: call it with arguments\n");
        fprintf(stderr, "    = hint: a bare function name is the function itself, not its result\n");
        fprintf(stderr, "zz: program failed\n");
        fflush(stderr);
        exit(1);
    }
    char *s = zz_value_to_display_string(&v);
    return zz_str_owned(s);
}

/// `__zz_io_print_args(arr, sep, newline)` — format every element of `arr`
/// (unwrap `.ok`/`.some`, `.none` → `none`, `.err` → throw, functions →
/// error), join with `sep`, append `\n` when `newline` is true, and write
/// the result to stdout exactly once. Any `.err` element throws before
/// anything is written, mirroring the Rust `io_print_args` native.
zz_value zz_io_print_args(zz_value arr, zz_value sep, zz_value newline, int *err) {
    if (arr.tag != ZZ_ARRAY || !arr.arr) { *err = 1; return zz_unit(); }
    if (sep.tag != ZZ_STR || !sep.s) { *err = 1; return zz_unit(); }
    const char *sep_s = zz_str_cptr(sep.s);
    size_t sep_len = sep.s->len;
    bool nl = newline.tag == ZZ_BOOL && newline.b;

    size_t n = arr.arr->len;
    SB sb = { NULL, 0, 0 };

    for (size_t i = 0; i < n; i++) {
        if (i > 0) sb_str(&sb, sep_s, sep_len);
        zz_value item = arr.arr->items[i];
        // Unwrap Ok/Some layers (mirrors `zz_io_format`).
        for (;;) {
            if (item.tag == ZZ_RESULT_OK && item.payload) { item = *item.payload; continue; }
            if (item.tag == ZZ_OPTION_SOME && item.payload) { item = *item.payload; continue; }
            break;
        }
        if (item.tag == ZZ_OPTION_NONE) { sb_str(&sb, "none", 4); continue; }
        if (item.tag == ZZ_RESULT_ERR && item.payload) {
            zz_throw_printed_err(item.payload);
            /* zz_throw_printed_err exits the process; no cleanup needed */
        }
        if (item.tag == ZZ_NATIVE || item.tag == ZZ_FUNC) {
            fprintf(stderr, "error: cannot format function value: call it with arguments\n");
            fprintf(stderr, "    = hint: a bare function name is the function itself, not its result\n");
            fprintf(stderr, "zz: program failed\n");
            fflush(stderr);
            exit(1);
        }
        char *s = zz_value_to_display_string(&item);
        sb_str(&sb, s, strlen(s));
        free(s);
    }
    if (nl) sb_str(&sb, "\n", 1);

    char *out = sb_take(&sb);
    zz_value result = zz_str_owned(out); // takes ownership of `out`
    zz_io_stdout_write(result, err);
    zz_release(&result);
    return zz_unit();
}

/// `__zz_io_print_one(v)` — format `v` (unwrap `.ok`/`.some`, `.none` →
/// `none`, `.err` → throw, functions → error) and write to stdout exactly
/// once. Single-argument fast path for `print(v)`.
zz_value zz_io_print_one(zz_value v, int *err) {
    SB sb = { NULL, 0, 0 };

    // Unwrap Ok/Some layers (mirrors `zz_io_format`).
    for (;;) {
        if (v.tag == ZZ_RESULT_OK && v.payload) { v = *v.payload; continue; }
        if (v.tag == ZZ_OPTION_SOME && v.payload) { v = *v.payload; continue; }
        break;
    }

    if (v.tag == ZZ_OPTION_NONE) {
        sb_str(&sb, "none", 4);
    } else if (v.tag == ZZ_RESULT_ERR && v.payload) {
        zz_throw_printed_err(v.payload);
        free(sb.buf);
        return zz_unit(); // unreachable: zz_throw_printed_err exits
    } else if (v.tag == ZZ_NATIVE || v.tag == ZZ_FUNC) {
        fprintf(stderr, "error: cannot format function value: call it with arguments\n");
        fprintf(stderr, "    = hint: a bare function name is the function itself, not its result\n");
        fprintf(stderr, "zz: program failed\n");
        fflush(stderr);
        free(sb.buf);
        exit(1);
    } else {
        char *s = zz_value_to_display_string(&v);
        sb_str(&sb, s, strlen(s));
        free(s);
    }

    char *out = sb_take(&sb);
    zz_value result = zz_str_owned(out);
    zz_io_stdout_write(result, err);
    zz_release(&result);
    return zz_unit();
}

/// `__zz_io_println_one(v)` — like `zz_io_print_one` but appends `\n`.
/// Single-argument fast path for `println(v)`.
zz_value zz_io_println_one(zz_value v, int *err) {
    SB sb = { NULL, 0, 0 };

    // Unwrap Ok/Some layers (mirrors `zz_io_format`).
    for (;;) {
        if (v.tag == ZZ_RESULT_OK && v.payload) { v = *v.payload; continue; }
        if (v.tag == ZZ_OPTION_SOME && v.payload) { v = *v.payload; continue; }
        break;
    }

    if (v.tag == ZZ_OPTION_NONE) {
        sb_str(&sb, "none", 4);
    } else if (v.tag == ZZ_RESULT_ERR && v.payload) {
        zz_throw_printed_err(v.payload);
        free(sb.buf);
        return zz_unit(); // unreachable: zz_throw_printed_err exits
    } else if (v.tag == ZZ_NATIVE || v.tag == ZZ_FUNC) {
        fprintf(stderr, "error: cannot format function value: call it with arguments\n");
        fprintf(stderr, "    = hint: a bare function name is the function itself, not its result\n");
        fprintf(stderr, "zz: program failed\n");
        fflush(stderr);
        free(sb.buf);
        exit(1);
    } else {
        char *s = zz_value_to_display_string(&v);
        sb_str(&sb, s, strlen(s));
        free(s);
    }

    sb_str(&sb, "\n", 1);

    char *out = sb_take(&sb);
    zz_value result = zz_str_owned(out);
    zz_io_stdout_write(result, err);
    zz_release(&result);
    return zz_unit();
}

/// `time.now_ms()` — monotonic milliseconds since an arbitrary epoch,
/// matching the stdlib native's behavior for elapsed-time measurements.
/// The `zz_value` arg is ignored (native has zero zz-level arguments).
zz_value zz_time_now_ms(zz_value unused, int *err) {
    (void)unused;
    (void)err;
    return zz_int(zz_mono_now());
}

/// `time.sleep_ms(ms)` — sleep for the given number of milliseconds.
zz_value zz_time_sleep_ms(zz_value ms, int *err) {
    (void)err;
    int64_t m = ms.tag == ZZ_INT ? ms.i : 0;
    zz_sleep_ms(m);
    return zz_unit();
}
// =====================================================================
//  Deep copy for thread boundaries (snapshot isolation)
//
//  `zz_clone` shares heap objects via refcounts — wrong when a value moves
//  to another thread: sharing the string refcount is racy (now atomic, but
//  sharing arena pointers is fatal — arenas are thread-local), and sharing
//  closure cells aliases mutable state across threads. `zz_value_dup`
//  instead builds a fully independent, heap-owned copy: the receiving
//  thread can free or mutate it without touching the sender's memory.
//  Handles (channels, join handles, sockets, db) are intentionally shared
//  by pointer — they are the communication mechanism itself.
// =====================================================================

// Pointer memo so cyclic values (arrays/dicts/closures referencing
// themselves) terminate and shared subgraphs stay shared within one copy.
// Open-addressing hash table keyed by source pointer: expected O(1) get/put
// instead of the old O(n) linear scan. NULL src marks an empty slot (callers
// never memoize NULL — they guard before calling). Small memos start in a
// caller-provided inline store (spawn closures typically memoize 1–2
// entries); growth promotes to a heap table.
typedef struct {
    const void *src;
    zz_value dst;
} zz_dup_entry;

typedef struct {
    zz_dup_entry *items;   // hash table slots (power-of-two cap, open addressing)
    size_t len;            // number of occupied slots
    size_t cap;            // table capacity
    int owned;             // 1 once items is heap (must be freed by the owner)
} zz_dup_memo;

// FNV-1a hash of a pointer value.
static uint64_t zz_dup_ptr_hash(const void *p) {
    uint64_t h = 1469598103934665603ULL;
    const unsigned char *b = (const unsigned char *)&p;
    for (size_t i = 0; i < sizeof(p); i++) {
        h ^= b[i];
        h *= 1099511628211ULL;
    }
    return h;
}

static int zz_dup_memo_get(zz_dup_memo *m, const void *src, zz_value *out) {
    if (m->cap == 0) return 0;
    size_t mask = m->cap - 1;
    size_t i = (size_t)zz_dup_ptr_hash(src) & mask;
    while (m->items[i].src != NULL) {
        if (m->items[i].src == src) {
            *out = m->items[i].dst;
            return 1;
        }
        i = (i + 1) & mask;
    }
    return 0;
}

// Small-copy fast path: the first entries ride in a caller-provided inline
// store (spawn closures typically memoize 1–2 entries), so the common dup
// pays zero allocator traffic for bookkeeping.
#define ZZ_DUP_INLINE_CAP 8

static void zz_dup_memo_put(zz_dup_memo *m, const void *src, zz_value dst) {
    // Grow when load factor would exceed 3/4.
    if (m->cap == 0 || (m->len + 1) * 4 > m->cap * 3) {
        size_t nc = m->cap == 0 ? ZZ_DUP_INLINE_CAP : m->cap * 2;
        zz_dup_entry *nb = (zz_dup_entry *)calloc(nc, sizeof(zz_dup_entry));
        if (!nb) return; // memo is best-effort dedup; the copy stays correct
        size_t nmask = nc - 1;
        for (size_t i = 0; i < m->cap; i++) {
            if (m->items[i].src == NULL) continue;
            size_t j = (size_t)zz_dup_ptr_hash(m->items[i].src) & nmask;
            while (nb[j].src != NULL) j = (j + 1) & nmask;
            nb[j] = m->items[i];
        }
        if (m->owned) free(m->items);
        m->items = nb;
        m->cap = nc;
        m->owned = 1;
    }
    size_t mask = m->cap - 1;
    size_t i = (size_t)zz_dup_ptr_hash(src) & mask;
    while (m->items[i].src != NULL) {
        if (m->items[i].src == src) {
            m->items[i].dst = dst; // update existing entry
            return;
        }
        i = (i + 1) & mask;
    }
    m->items[i].src = src;
    m->items[i].dst = dst;
    m->len++;
}

// ---- closure rep block pool (B4-lite slab) -------------------------------
// Spawn bursts allocate + free one fused rep block per task across threads
// (main allocates, worker frees) — exactly the traffic glibc malloc
// handles worst (~450ns/op with cross-thread frees; tcmalloc proved 4x).
// This pool caches freed blocks by size class behind tiny critical
// sections (~10 instructions vs malloc's hundreds), so burst traffic
// recycles without touching the allocator. Bounded (cap per class),
// overflow-agnostic (unknown sizes malloc/free normally — always correct).
#define ZZ_REP_POOL_CLASSES 7
static const size_t zz_rep_pool_buckets[ZZ_REP_POOL_CLASSES] = {
    128, 256, 512, 1024, 2048, 4096, 8192
};
#define ZZ_REP_POOL_CAP 256 // max cached blocks per class

typedef struct {
    zz_mtx_t lock;
    void *head;   // stack of free blocks (next pointer in first word)
    size_t count;
} zz_rep_pool_t;

static zz_rep_pool_t zz_rep_pools[ZZ_REP_POOL_CLASSES];
static zz_once_t zz_rep_pool_once = ZZ_ONCE_INIT;

static void zz_rep_pool_init(void) {
    for (int i = 0; i < ZZ_REP_POOL_CLASSES; i++) {
        zz_mtx_init(&zz_rep_pools[i].lock);
        zz_rep_pools[i].head = NULL;
        zz_rep_pools[i].count = 0;
    }
}

// Smallest class holding `need` bytes, or -1 past the largest bucket.
static int zz_rep_pool_class(size_t need) {
    for (int i = 0; i < ZZ_REP_POOL_CLASSES; i++) {
        if (zz_rep_pool_buckets[i] >= need) return i;
    }
    return -1;
}

// Checkout a block of at least `need` bytes: pooled bucket when one fits
// (the caller lays out by needed dims — a bigger bucket's prefix is
// identical), exact malloc on overflow. NULL only when malloc fails.
static void *zz_rep_block_checkout(size_t need) {
    zz_once(&zz_rep_pool_once, zz_rep_pool_init);
    int c = zz_rep_pool_class(need);
    if (c < 0) return malloc(need);
    zz_rep_pool_t *p = &zz_rep_pools[c];
    zz_mtx_lock(&p->lock);
    void *b = p->head;
    if (b) {
        p->head = *(void **)b;
        p->count--;
    }
    zz_mtx_unlock(&p->lock);
    if (b) return b;
    return malloc(zz_rep_pool_buckets[c]);
}

// Return a block of recorded checkout size `size`. Only exact bucket
// sizes rejoin their class (checkout stores bucket sizes; overflow
// exact-mallocs and foreign blocks fall through to free). Full pools fall
// through the same way — always correct, just uncached.
static void zz_rep_block_checkin(void *block, size_t size) {
    int c = zz_rep_pool_class(size);
    if (c < 0 || zz_rep_pool_buckets[c] != size) {
        free(block);
        return;
    }
    zz_rep_pool_t *p = &zz_rep_pools[c];
    zz_mtx_lock(&p->lock);
    if (p->count < ZZ_REP_POOL_CAP) {
        *(void **)block = p->head;
        p->head = block;
        p->count++;
        block = NULL;
    }
    zz_mtx_unlock(&p->lock);
    if (block) free(block);
}

static zz_value zz_value_dup_inner(zz_value v, int *err, zz_dup_memo *m);

// Build a worker-owned fused closure rep directly from capture cells:
// one block holds header + env ptrs + kinds + sizes + inline VALUE cells
// (deep-copied via the memo) + inline RAW bytes (memcpy). Zero per-cell
// mallocs. Shared by the spawn-dup path and the `zz_spawn_ex` fast path
// below (which skips the intermediate call-site rep entirely).
//
// `kinds`/`sizes` may be NULL (all VALUE, default sizes — the untyped
// make convention). On OOM returns a null-payload closure (calls on it
// evaluate to unit); callers must not memoize that as a copy.
static zz_value zz_closure_dup_build(zz_dispatch_fn fn, void **env,
                                     const unsigned char *kinds,
                                     const size_t *sizes, size_t nenv,
                                     int is_green, int *err, zz_dup_memo *m) {
    size_t nval = 0;
    size_t nraw = 0;
    for (size_t i = 0; i < nenv; i++) {
        unsigned char kind = kinds ? kinds[i] : ZZ_CELL_VALUE;
        size_t size = sizes ? sizes[i] : sizeof(zz_value);
        if (kind != ZZ_CELL_RAW) {
            nval++;
        } else {
            nraw = (nraw + 15) & ~(size_t)15;
            nraw += size;
        }
    }
    zz_closure_rep *nr;
    size_t block_size;
    {
        size_t need = zz_rep_block_size(nenv, nval, nraw);
        int c = zz_rep_pool_class(need);
        // Pooled checkout (bucket-sized, recorded for exact checkin) or
        // exact malloc on overflow. The layout below addresses by needed
        // dims only, so a roomier bucket's prefix is identical.
        nr = (zz_closure_rep *)zz_rep_block_checkout(need);
        block_size = c < 0 ? need : zz_rep_pool_buckets[c];
    }
    if (!nr) {
        // OOM degradation: null-payload closure (calls evaluate to unit,
        // spawns report via err). Callers never memoize this as a copy.
        if (err) *err = 1;
        zz_value oom;
        oom.tag = ZZ_NATIVE;
        oom.payload = NULL;
        return oom;
    }
    nr->fn = fn;
    nr->nenv = nenv;
    nr->is_green = is_green;
    nr->embedded = 1;
    nr->inline_vals = 1;
    nr->block_size = block_size;
    unsigned char *rk;
    size_t *rs;
    zz_value *rv;
    char *rr;
    zz_rep_block_layout(nr, nval, &rk, &rs, &rv, &rr);
    nr->cell_kind = nenv ? rk : NULL;
    nr->cell_size = nenv ? rs : NULL;
    size_t vi = 0;
    for (size_t i = 0; i < nenv; i++) {
        unsigned char kind = kinds ? kinds[i] : ZZ_CELL_VALUE;
        size_t size = sizes ? sizes[i] : sizeof(zz_value);
        rk[i] = kind;
        rs[i] = size;
        if (kind == ZZ_CELL_RAW) {
            // Unboxed cell: bitwise copy into the inline raw section.
            // (Interior pointers, e.g. refcounted strings inside unboxed
            // struct cells, are shared — documented limitation; never
            // misread as zz_value, which segfaulted.)
            uintptr_t aligned = ((uintptr_t)rr + 15) & ~(uintptr_t)15;
            char *slot = (char *)aligned;
            if (env[i] && size) memcpy(slot, env[i], size);
            nr->env[i] = slot;
            rr = slot + size;
        } else {
            nr->env[i] = &rv[vi++];
            rv[vi - 1] = env[i] ? zz_value_dup_inner(*(zz_value *)env[i], err, m)
                                : zz_unit();
        }
    }
    zz_value out;
    out.tag = ZZ_NATIVE;
    out.payload = (zz_value *)nr;
    return out;
}

static zz_value zz_value_dup_inner(zz_value v, int *err, zz_dup_memo *m) {
    switch (v.tag) {
    case ZZ_INT:
    case ZZ_FLOAT:
    case ZZ_BOOL:
    case ZZ_UNIT:
        return v;
    case ZZ_STR: {
        if (!v.s) return v;
        // Interned literals are immortal process singletons: share freely.
        if (v.s->interned) return v;
        // Otherwise build an independent heap-owned copy. This also heals
        // arena strings (refs==0 sentinel): the copy is a normal refcounted
        // heap string, safe to free on any thread.
        zz_str *s = str_alloc(v.s->len);
        memcpy(zz_str_ptr(s), zz_str_cptr(v.s), v.s->len);
        zz_str_ptr(s)[v.s->len] = '\0';
        zz_value out;
        out.tag = ZZ_STR;
        out.s = s;
        return out;
    }
    case ZZ_ARRAY: {
        if (!v.arr) return v;
        zz_value hit;
        if (zz_dup_memo_get(m, v.arr, &hit)) return hit;
        zz_value out = zz_array_new();
        if (!out.arr) {
            if (err) *err = 1;
            return v;
        }
        // Memoize before recursing so self-referential arrays terminate.
        zz_dup_memo_put(m, v.arr, out);
        for (size_t i = 0; i < v.arr->len; i++) {
            // NOTE: zz_array_push moves (no clone) — ownership transfers.
            zz_array_push(out.arr, zz_value_dup_inner(v.arr->items[i], err, m));
        }
        return out;
    }
    case ZZ_BYTES: {
        // Buffers are immutable: share the store (retain), never copy.
        if (!v.bytes) return v;
        zz_retain_bytes(v.bytes);
        return v;
    }
    case ZZ_RANGE: {
        // Ranges are immutable and tiny: deep-copy the triple so the
        // worker owns its box outright (no cross-thread refcount
        // traffic, no aliasing of the spawner's box).
        if (!v.range) return v;
        zz_range *r = (zz_range *)malloc(sizeof(zz_range));
        if (!r) { if (err) *err = 1; return v; }
        r->refs = 1;
        r->start = v.range->start;
        r->end = v.range->end;
        r->step = v.range->step;
        zz_value out;
        out.tag = ZZ_RANGE;
        out.range = r;
        return out;
    }
    case ZZ_DICT: {
        if (!v.dict) return v;
        zz_value hit;
        if (zz_dup_memo_get(m, v.dict, &hit)) return hit;
        zz_value out = zz_dict_new();
        if (!out.dict) {
            if (err) *err = 1;
            return v;
        }
        zz_dup_memo_put(m, v.dict, out);
        for (size_t i = 0; i < v.dict->len; i++) {
            zz_value k = zz_value_dup_inner(v.dict->entries[i].key, err, m);
            zz_value val = zz_value_dup_inner(v.dict->entries[i].val, err, m);
            // `zz_dict_set` retains the key and adopts the value; drop the
            // key temp so the duplicate owns exactly one share.
            zz_dict_set(out.dict, k, val);
            zz_release(&k);
        }
        return out;
    }
    case ZZ_TUPLE: {
        if (!v.payload) return v;
        // Tuple boxes keep their plain allocation: `ZZ_TUPLE` has no
        // clone/release arms, so there is no shared-ownership to track.
        zz_value *p = (zz_value *)malloc(sizeof(zz_value));
        if (!p) { if (err) *err = 1; return v; }
        *p = zz_value_dup_inner(*v.payload, err, m);
        zz_value out = v;
        out.payload = p;
        return out;
    }
    case ZZ_OPTION_SOME:
    case ZZ_RESULT_OK:
    case ZZ_RESULT_ERR:
    case ZZ_JSON: {
        if (!v.payload) return v;
        zz_value *p = zz_vbox_new(zz_value_dup_inner(*v.payload, err, m));
        if (!p) { if (err) *err = 1; return v; }
        zz_value out = v;
        out.payload = p;
        return out;
    }
    case ZZ_WEAK: {
        if (!v.weak) return v;
        __atomic_add_fetch(&v.weak->weak, 1, __ATOMIC_RELAXED);
        return v;
    }
    case ZZ_OBJECT: {
        if (!v.obj) return v;
        zz_value hit;
        if (zz_dup_memo_get(m, v.obj, &hit)) return hit;
        size_t n = v.obj->len;
        zz_object *o = (zz_object *)malloc(sizeof(zz_object) + n * 2 * sizeof(zz_value));
        if (!o) { if (err) *err = 1; return v; }
        o->refs = 1;
        o->type_name = v.obj->type_name; // static C string: share
        o->len = n;
        zz_value out;
        out.tag = ZZ_OBJECT;
        out.obj = o;
        zz_dup_memo_put(m, v.obj, out);
        for (size_t i = 0; i < n * 2; i++) {
            o->fields[i] = zz_value_dup_inner(v.obj->fields[i], err, m);
        }
        return out;
    }
    case ZZ_FUNC: {
        if (!v.fn) return v;
        zz_value hit;
        if (zz_dup_memo_get(m, v.fn, &hit)) return hit;
        zz_func *f = (zz_func *)malloc(sizeof(zz_func));
        if (!f) { if (err) *err = 1; return v; }
        f->refs = 1;
        f->fn = zz_value_dup_inner(v.fn->fn, err, m);
        f->env_len = v.fn->env_len;
        f->env = f->env_len ? (zz_value *)malloc(f->env_len * sizeof(zz_value)) : NULL;
        if (f->env_len && !f->env) {
            free(f);
            if (err) *err = 1;
            return v;
        }
        zz_value out;
        out.tag = ZZ_FUNC;
        out.fn = f;
        zz_dup_memo_put(m, v.fn, out);
        for (size_t i = 0; i < f->env_len; i++) {
            f->env[i] = zz_value_dup_inner(v.fn->env[i], err, m);
        }
        return out;
    }
    case ZZ_NATIVE: {
        // Closure value: duplicate the rep with FRESH cells holding
        // duplicates of the captured values. VALUE cells deep-copy;
        // RAW cells (unboxed int/bool/double/struct captures) get a
        // fresh cell with the same bytes — the worker's writes stay
        // invisible to the spawner (and vice versa) either way. This is
        // the core of spawn snapshot isolation. Memoized: closures shared
        // between cells stay shared within one copy.
        zz_dispatch_fn fn = zz_closure_target(v);
        if (!fn) return v;
        size_t nenv = 0;
        void **env = zz_closure_env(v, &nenv);
        if (!env || nenv == 0) return zz_closure_make(fn);
        // Memo key: the rep payload (shared closures dedup).
        zz_value hit;
        if (v.payload && zz_dup_memo_get(m, v.payload, &hit)) return hit;
        int is_green = v.tag == ZZ_NATIVE && v.payload
            && ((zz_closure_rep *)(void *)v.payload)->is_green;
        // Forward the source rep's own kinds/sizes (NULL when untyped —
        // the helper applies the same defaults `cell_info` would).
        const unsigned char *sk = NULL;
        const size_t *ss = NULL;
        if (v.tag == ZZ_NATIVE && v.payload) {
            zz_closure_rep *sr = (zz_closure_rep *)(void *)v.payload;
            sk = sr->cell_kind;
            ss = sr->cell_size;
        }
        zz_value out = zz_closure_dup_build(fn, env, sk, ss, nenv,
                                            is_green, err, m);
        // `zz_closure_dup_build` degrades to a null-payload closure on OOM;
        // only memoize real, non-null copies so a later dup of the source is
        // not handed the broken memoized copy (silent data loss).
        if (out.payload != NULL && out.payload != v.payload) {
            if (v.payload) zz_dup_memo_put(m, v.payload, out);
        }
        return out;
    }
    default:
        // Handles (chan, task join, tcp, db) and anything else: shared by
        // pointer. They are the communication mechanism, not data.
        return v;
    }
}

// Deep-copy a value for transfer across a thread boundary. See above.
zz_value zz_value_dup(zz_value v) {
    zz_dup_entry inline_store[ZZ_DUP_INLINE_CAP] = {0};
    zz_dup_memo m = {inline_store, 0, ZZ_DUP_INLINE_CAP, 0};
    int discarded_err = 0;
    zz_value out = zz_value_dup_inner(v, &discarded_err, &m);
    if (m.owned) free(m.items);
    return out;
}
// =====================================================================
//  Thread-safe channels (pthread-based)
// =====================================================================

// Forward declarations for the M:N executor below (defined after the
// spawn code): worker-thread flag and park-capacity gate for top-up
// discipline.
static __thread int zz_is_worker;
static void zz_executor_top_up(void);
static size_t zz_executor_parked(void);
// Executor task unit + routing (full executor block lives below; the
// channel handoff paths need these earlier).
typedef struct zz_task_st {
    zz_value fn;
    zz_task_join *join;
    zz_task_frame *frame;
} zz_task_t;
static void zz_enqueue_task(zz_task_t task);
// Run one task to completion-or-suspend (executor trampoline, defined
// below; forward because the channel handoff path can invoke it inline).
static void zz_run_task(zz_task_t task);
// Run one pending task instead of parking in a blocking wait (helping —
// audit CRITICAL-1 fix; defined after the trampoline). Returns 1 when a
// task was run (caller rechecks its predicate), 0 when idle or past the
// nesting cap (caller parks normally).
static int zz_worker_help_once(void);
// Run a handed-off task synchronously on the sender's thread when the
// nesting budget allows (defined after the trampoline). Returns 1 when
// the task was run inline (caller must NOT enqueue), 0 when the budget
// is exhausted (caller falls back to queueing).
static int zz_handoff_run_inline(zz_task_t task);
// Green handoff helper (defined in the B3 block below, used by send).
static int zz_chan_handoff_locked(
    zz_chan *ch, zz_value v, zz_task_t *task_out, int *is_task_out);
static void zz_chan_wake_sender(zz_chan *ch);

zz_value zz_chan_new(zz_value unused, int *err) {
    (void)unused;
    (void)err;
    // Round the size up to a multiple of 64 because aligned_alloc requires
    // size % align == 0; the extra padding is harmless.
    size_t chan_size = sizeof(zz_chan);
    size_t alloc_size = (chan_size + 63) & ~(size_t)63;
    zz_chan *ch = (zz_chan *)ZZ_ALIGNED_ALLOC(alloc_size, 64);
    if (!ch) {
        fprintf(stderr, "zz: out of memory (channel)\n");
        exit(1);
    }
    ch->ring = (zz_ring_cell *)malloc(sizeof(zz_ring_cell) * ZZ_RING_CAP);
    if (!ch->ring) {
        ZZ_ALIGNED_FREE(ch);
        fprintf(stderr, "zz: out of memory (channel ring)\n");
        exit(1);
    }
    // Cell i starts with sequence i (first lap ready); counters at 0.
    for (size_t i = 0; i < ZZ_RING_CAP; i++) {
        __atomic_store_n(&ch->ring[i].seq, i, __ATOMIC_RELAXED);
    }
    __atomic_store_n(&ch->ring_head, 0, __ATOMIC_RELAXED);
    __atomic_store_n(&ch->ring_tail, 0, __ATOMIC_RELAXED);
    zz_mtx_init(&ch->lock);
    zz_cnd_init(&ch->cond);
    ch->len = 0;
    ch->cap = 16;
    ch->head = 0;
    ch->tail = 0;
    ch->queue = (zz_value *)malloc(sizeof(zz_value) * ch->cap);
    if (!ch->queue) {
        free(ch->ring);
        ZZ_ALIGNED_FREE(ch);
        fprintf(stderr, "zz: out of memory (channel buffer)\n");
        exit(1);
    }
    __atomic_store_n(&ch->sleepers, 0, __ATOMIC_RELAXED);
    __atomic_store_n(&ch->spill_count, 0, __ATOMIC_RELAXED);
    ch->spill_cap = ZZ_CHAN_SPILL_CAP;
    ch->gwait_head = NULL;
    ch->swait_head = NULL;
    ch->swait_tail = NULL;
    __atomic_store_n(&ch->swait_count, 0, __ATOMIC_RELAXED);
    ch->gwait_tail = NULL;
    ch->gwait_pool = NULL;
    ch->gwait_pool_n = 0;
    __atomic_store_n(&ch->green_waiters, 0, __ATOMIC_RELAXED);
    ch->senders = 1;
    ch->closed = 0;

    __atomic_store_n(&ch->gparked, 0, __ATOMIC_RELAXED);
    zz_value v;
    v.tag = ZZ_CHAN;
    v.chan = ch;
    return v;
}

// Vyukov MPMC bounded-ring enqueue, non-blocking. Returns 1 on success
// (ownership of `v` transferred into the cell); 0 when full or contended
// past the retry budget (caller spills to the mutex queue — value NOT
// consumed). Bounded retries: a racing peer usually settles in one or
// two; sustained contention means the slow path is the right call.
static int zz_ring_try_enqueue(zz_chan *ch, zz_value v) {
    for (int attempt = 0; attempt < 4; attempt++) {
        size_t pos = __atomic_load_n(&ch->ring_tail, __ATOMIC_RELAXED);
        zz_ring_cell *cell = &ch->ring[pos & ZZ_RING_MASK];
        // seq == pos: our slot. seq < pos: full. seq > pos: a racing
        // producer claimed ahead — reload and retry.
        size_t seq = __atomic_load_n(&cell->seq, __ATOMIC_ACQUIRE);
        long dif = (long)(seq - pos);
        if (dif == 0) {
            if (__atomic_compare_exchange_n(&ch->ring_tail, &pos, pos + 1, 1,
                                            __ATOMIC_ACQ_REL, __ATOMIC_RELAXED)) {
                // Claimed: exclusive owner until publish (only the CAS
                // winner writes a cell whose seq matched).
                cell->value = v;
                __atomic_store_n(&cell->seq, pos + 1, __ATOMIC_RELEASE);
                return 1;
            }
            // CAS lost: another producer won — retry with fresh pos.
        } else if (dif < 0) {
            return 0;
        }
        // dif > 0: fall through to reload.
    }
    return 0;
}

// Vyukov MPMC bounded-ring dequeue, non-blocking. Returns 1 with the
// value moved into `*out` on success; 0 when empty or contended past
// the retry budget (caller re-checks under the channel mutex before
// parking — no lost wakeups by construction).
static int zz_ring_try_dequeue(zz_chan *ch, zz_value *out) {
    for (int attempt = 0; attempt < 4; attempt++) {
        size_t pos = __atomic_load_n(&ch->ring_head, __ATOMIC_RELAXED);
        zz_ring_cell *cell = &ch->ring[pos & ZZ_RING_MASK];
        // seq == pos+1: value published for us. Less: the producer hasn't
        // published this lap yet (empty). Greater: a racing consumer
        // claimed ahead — reload and retry.
        size_t seq = __atomic_load_n(&cell->seq, __ATOMIC_ACQUIRE);
        long dif = (long)(seq - (pos + 1));
        if (dif == 0) {
            if (__atomic_compare_exchange_n(&ch->ring_head, &pos, pos + 1, 1,
                                            __ATOMIC_ACQ_REL, __ATOMIC_RELAXED)) {
                // Claimed: take ownership, then free the cell for lap
                // pos+CAP (seq skips a full capacity ahead so neither
                // side mistakes laps).
                *out = cell->value;
                __atomic_store_n(&cell->seq, pos + ZZ_RING_CAP, __ATOMIC_RELEASE);
                return 1;
            }
        } else if (dif < 0) {
            return 0;
        }
    }
    return 0;
}

// Estimated ring depth (concurrent producers/consumers make this stale on
// arrival — only for sleep predicates that re-check; never for protocol
// decisions).
static size_t zz_ring_len_estimate(zz_chan *ch) {
    size_t tail = __atomic_load_n(&ch->ring_tail, __ATOMIC_ACQUIRE);
    size_t head = __atomic_load_n(&ch->ring_head, __ATOMIC_ACQUIRE);
    size_t n = tail - head;
    return n > ZZ_RING_CAP ? ZZ_RING_CAP : n;
}

zz_value zz_chan_send(zz_value chan, zz_value val, int *err) {
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    // The dup happens before publish either way (ownership transfers
    // into the cell/queue, exactly like the old queue push — the
    // receiving thread frees or keeps it without touching the sender's
    // memory). Scalars are copied by value, so skip the memo setup that
    // `zz_value_dup` pays to deep-copy heap tags; `zz_value_dup_inner`
    // returns them unchanged anyway.
    zz_value owned;
    if (val.tag == ZZ_INT || val.tag == ZZ_FLOAT || val.tag == ZZ_BOOL
        || val.tag == ZZ_UNIT) {
        owned = val;
    } else {
        owned = zz_value_dup(val);
    }
    // Single decision point under `lock`: queued green waiters are
    // served first (they registered on empty tiers, so they predate
    // anything we could enqueue), else the value goes to the ring (or
    // the spill when the ring is full).
    //
    // The lock is load-bearing, not just a queue guard: waiter
    // registration (verify-empty + register) runs under this same lock,
    // so the two decisions are mutually ordered — either the waiter
    // sees our value (no suspend) or we see the waiter (handoff). A
    // lock-free pre-check would leave an unordered hole (stale-zero
    // count vs late registration + early publish = orphaned value with
    // a suspended waiter). One uncontended mutex (~20ns) per send is
    // the same trade Go's channels make; receives keep their fully
    // lock-free fast path.
    zz_mtx_lock(&ch->lock);
        // Closed channel: reject new sends (sender has called close).
        if (ch->closed) {
            zz_release(&owned);
            zz_mtx_unlock(&ch->lock);
            // AOT `zz_call_native1` ignores *err, so abort directly instead of
            // silently returning unit (which would diverge from VM).
            fprintf(stderr, "zz: error: chan.send: channel closed\n");
            exit(1);
        }

    {
        zz_task_t wt;
        int wis_task = 0;
        if (zz_chan_handoff_locked(ch, owned, &wt, &wis_task)) {
            int gparked =
                __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
            zz_mtx_unlock(&ch->lock);
            // Direct worker handoff: run a suspended task waiter
            // synchronously on this thread instead of routing it through
            // the executor queue. In the rendezvous steady state (ping-pong)
            // the waiter runs NOW — its reply lands in the ring before this
            // sender even reaches `recv` — so the round trip pays zero
            // queue hops, zero thread hops, and zero futex park/wake pairs.
            // Falls back to queueing past the nesting budget.
            if (wis_task && !zz_handoff_run_inline(wt)) zz_enqueue_task(wt);
            if (gparked) {
                zz_mtx_lock(&ch->lock);
                zz_cnd_broadcast(&ch->cond);
                zz_mtx_unlock(&ch->lock);
            }
            *err = 0;
            return zz_unit();
        }
    }
    if (zz_ring_try_enqueue(ch, owned)) {
        // Counted sleepers: sends skip the condvar notify when zero, so
        // waiter-free traffic pays no futex wake.
        int wake = __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) > 0;
        zz_mtx_unlock(&ch->lock);
        if (wake) {
            zz_mtx_lock(&ch->lock);
            zz_cnd_signal(&ch->cond);
            zz_mtx_unlock(&ch->lock);
        }
        *err = 0;
        return zz_unit();
    }
    // Spill queue bounded: once full, park the sender instead of growing
    // RSS without bound (OOM on fast producer / slow-or-no consumer).
    if (__atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE)
        >= ch->spill_cap) {
        // Green task (suspendable frame): suspend — the trampoline parks
        // the task; a recv drain requeues it to re-run zz_chan_send_green.
        zz_task_frame *fr = zz_green_frame();
        if (fr) {
            zz_mtx_unlock(&ch->lock);
            *err = 0;
            zz_suspend_verdict = 1;
            return zz_unit();
        }
        // Sync frame / worker without green context: block on the condvar
        // until a recv drains the spill below the cap.
        __atomic_add_fetch(&ch->sleepers, 1, __ATOMIC_ACQ_REL);
        while (__atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE)
               >= ch->spill_cap) {
            zz_cnd_wait(&ch->cond, &ch->lock);
        }
        __atomic_sub_fetch(&ch->sleepers, 1, __ATOMIC_ACQ_REL);
    }
    // Grow the spill buffer before writing: cap starts at 16 and a fast
    // producer can spill far past it (au7 flood spills ~48k values).
    if (ch->len == ch->cap) {
        size_t new_cap = ch->cap * 2;
        zz_value *new_queue = (zz_value *)malloc(sizeof(zz_value) * new_cap);
        if (!new_queue) { zz_mtx_unlock(&ch->lock); *err = 1; return zz_unit(); }
        for (size_t j = 0; j < ch->len; j++)
            new_queue[j] = ch->queue[(ch->head + j) % ch->cap];
        free(ch->queue);
        ch->queue = new_queue;
        ch->cap = new_cap;
        ch->head = 0;
        ch->tail = ch->len;
    }
    ch->queue[ch->tail] = owned;
    ch->tail = (ch->tail + 1) % ch->cap;
    ch->len++;
    __atomic_add_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
    // Counted wake: the spill path serves no green waiters (handoff runs
    // first under the same lock), so with no classic sleepers parked the
    // signal is a pure futex waste. Gated like the ring path — the
    // announce-then-verify discipline on both counters keeps it airtight
    // (a sleeper registering after this read sees the published value and
    // never parks; one registered before is seen and woken).
    int wspill = __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) > 0
        || __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
    if (wspill) zz_cnd_signal(&ch->cond);
    zz_mtx_unlock(&ch->lock);
    *err = 0;
    return zz_unit();
}

zz_value zz_chan_recv(zz_value chan, int *err) {
    (void)err;
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    // Closed and drained: receivers observe `.none` instead of parking.
    if (ch->closed
        && __atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE) == 0
        && zz_ring_len_estimate(ch) == 0) {
        *err = 0;
        return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
    }

    // Fast path: lock-free ring pop, zero locks. Valid only while the
    // spill is empty — spilled values are older than anything that
    // arrived while the ring was full. Also gated on zero queued green
    // waiters (same discipline as the green fast path): a registered
    // waiter must observe every value.
    zz_value v;
    if (__atomic_load_n(&ch->green_waiters, __ATOMIC_ACQUIRE) == 0
        && __atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE) == 0
        && zz_ring_try_dequeue(ch, &v)) {
        return v;
    }
    // Adaptive spin: a rendezvous landing within microseconds (the
    // ping-pong steady state) costs PAUSEs instead of a futex pair.
    // Lock-free ring only, and only while BOTH tiers look empty: when
    // the spill is non-empty the value waits under the mutex — spinning
    // would burn ~10µs before taking the lock (measured 170x slowdown
    // draining a stocked buffer). Bounded (~1024) so a genuinely empty
    // channel still parks promptly. Breaks immediately when a green
    // waiter registers (its takes must observe every value — see the
    // fast-path gate above).
    if (__atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE) == 0) {
        for (int spin = 0; spin < 1024; spin++) {
            if (__atomic_load_n(&ch->green_waiters, __ATOMIC_ACQUIRE) != 0) {
                break;
            }
            if (__atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE) != 0) {
                break;
            }
            if (zz_ring_try_dequeue(ch, &v)) {
                return v;
            }
#if defined(__x86_64__) || defined(__i386__)
        __asm__ volatile("pause");
#elif defined(__aarch64__)
        __asm__ volatile("yield");
#else
        zz_state_yield_guard();
        zz_yield();
#endif
        }
    }
    // Slow loop: spill first (older than anything that arrived while the
    // ring was full), then the ring. A ring miss with both tiers
    // nominally non-empty is transient (a publisher mid-claim) — loop
    // and re-check rather than sleeping on a value already on its way.
    // Counted sleepers: sends skip the condvar notify when this is zero,
    // so waiter-free traffic pays no futex wake. Re-checked after every
    // wake (spurious wakeups and racing consumers just loop).
    //
    // The lock is taken per iteration (not held across the loop): helping
    // runs tasks that may use this same channel.
    // Top-up discipline: only when genuinely about to park (value
    // confirmed absent above — never on mere slow-path entry), at most
    // once per call, and only when no executor worker is already parked
    // to absorb the stranded deque (see zz_executor_top_up's own cap).
    // Unconditional top-up here spawned one immortal 1MB-stack thread
    // per blocking recv — 100k latency round-trips = 100k threads.
    int topped_up = 0;
    for (;;) {
        zz_mtx_lock(&ch->lock);
        if (ch->len > 0) {
            // O(1) pop from the spill head — no memmove.
            v = ch->queue[ch->head];
            ch->head = (ch->head + 1) % ch->cap;
            ch->len--;
            __atomic_sub_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
            // Wake one parked sender now that the spill is below the cap.
            if (__atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE) < ch->spill_cap
                && __atomic_load_n(&ch->swait_count, __ATOMIC_ACQUIRE) > 0) {
                zz_mtx_unlock(&ch->lock);
                zz_chan_wake_sender(ch);
                zz_mtx_lock(&ch->lock);
            }
            zz_mtx_unlock(&ch->lock);
            return v;
        }
        if (zz_ring_try_dequeue(ch, &v)) {
            zz_mtx_unlock(&ch->lock);
            return v;
        }
        if (zz_is_worker && !topped_up) {
            topped_up = 1;
            zz_executor_top_up();
        }
        // Helping (audit CRITICAL-1): a worker parks only when truly
        // idle. Otherwise it runs stranded deque/steal work and rechecks
        // the tiers — the lock is released across the run (the helped
        // task may itself use this channel) and announce-then-verify
        // below is unchanged, so no wakeup can be lost: we only sleep
        // while announced, and any sender in between either enqueued
        // (seen on recheck) or signaled (sleepers > 0).
        zz_mtx_unlock(&ch->lock);
        if (zz_worker_help_once()) continue;
        zz_mtx_lock(&ch->lock);
        if (ch->len > 0 || zz_ring_len_estimate(ch) > 0) {
            zz_mtx_unlock(&ch->lock);
            continue;
        }
        __atomic_sub_fetch(&ch->sleepers, 1, __ATOMIC_ACQ_REL);
        if (ch->closed && ch->len == 0 && zz_ring_len_estimate(ch) == 0) {
            zz_mtx_unlock(&ch->lock);
            *err = 0;
            return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
        }
        zz_mtx_unlock(&ch->lock);
    }
}
zz_value zz_chan_close(zz_value chan, int *err) {
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    zz_mtx_lock(&ch->lock);
    // Idempotent: a second close is a no-op.
    if (ch->closed) {
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        return zz_unit();
    }
    ch->closed = 1;
    if (ch->senders > 0) ch->senders--;
    int teardown = (ch->senders == 0 && ch->len == 0
        && zz_ring_len_estimate(ch) == 0
        && __atomic_load_n(&ch->green_waiters, __ATOMIC_ACQUIRE) == 0
        && __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) == 0
        && __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) == 0);
    if (teardown) {
        // Wake parked receivers so they observe closed+drained → .none.
        zz_cnd_broadcast(&ch->cond);
        zz_mtx_unlock(&ch->lock);
        zz_mtx_destroy(&ch->lock);
        zz_cnd_destroy(&ch->cond);
        free(ch->ring);
        free(ch->queue);
        free(ch);
    } else {
        // Wake parked receivers so they re-check closed+drained.
        if (__atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) > 0) {
            zz_cnd_broadcast(&ch->cond);
        }
        zz_mtx_unlock(&ch->lock);
    }
    *err = 0;
    return zz_unit();
}


zz_value zz_chan_send_batch(zz_value chan, zz_value arr, int *err) {
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    if (arr.tag != ZZ_ARRAY || !arr.arr) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    zz_array *a = arr.arr;
    // Lock-free fast path: enqueue every item into the ring, tracking
    // how many succeeded.
    size_t enqueued = 0;
    for (; enqueued < a->len; enqueued++) {
        if (!zz_ring_try_enqueue(ch, a->items[enqueued])) break;
    }
    if (enqueued == a->len
        && __atomic_load_n(&ch->green_waiters, __ATOMIC_ACQUIRE) == 0
        && __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) == 0) {
        // All enqueued lock-free. Still serve any green waiter that
        // registered between the last enqueue and this check (B3): without
        // the handoff the waiter is stranded with values sitting in the
        // ring that no future send hands off (lost wakeup). Mirror the
        // mutex path below and `zz_chan_send`.
        zz_mtx_lock(&ch->lock);
        {
            zz_task_t wt;
            int wis_task = 0;
            if (zz_chan_handoff_locked(ch, zz_unit(), &wt, &wis_task)) {
                int gparked = __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
                zz_mtx_unlock(&ch->lock);
                if (wis_task && !zz_handoff_run_inline(wt)) zz_enqueue_task(wt);
                if (gparked) {
                    zz_mtx_lock(&ch->lock);
                    zz_cnd_broadcast(&ch->cond);
                    zz_mtx_unlock(&ch->lock);
                }
                *err = 0;
                return zz_unit();
            }
        }
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        return zz_unit();
    }
    // Mutex path: enqueue remaining items (ring or spill), serve waiters.
    zz_mtx_lock(&ch->lock);
    for (size_t i = enqueued; i < a->len; i++) {
        if (!zz_ring_try_enqueue(ch, a->items[i])) {
            // Ring full — spill this and all remaining items.
            if (ch->len == ch->cap) {
                size_t new_cap = ch->cap * 2;
                zz_value *new_queue = (zz_value *)malloc(sizeof(zz_value) * new_cap);
                if (!new_queue) { zz_mtx_unlock(&ch->lock); *err = 1; return zz_unit(); }
                for (size_t j = 0; j < ch->len; j++)
                    new_queue[j] = ch->queue[(ch->head + j) % ch->cap];
                free(ch->queue);
                ch->queue = new_queue;
                ch->cap = new_cap;
                ch->head = 0;
                ch->tail = ch->len;
            }
            ch->queue[ch->tail] = a->items[i];
            ch->tail = (ch->tail + 1) % ch->cap;
            ch->len++;
            __atomic_add_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
        }
    }
    // Serve any green waiters from the ring (values already enqueued).
    {
        zz_task_t wt;
        int wis_task = 0;
        if (zz_chan_handoff_locked(ch, zz_unit(), &wt, &wis_task)) {
            int gparked = __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
            zz_mtx_unlock(&ch->lock);
            if (wis_task && !zz_handoff_run_inline(wt)) zz_enqueue_task(wt);
            if (gparked) {
                zz_mtx_lock(&ch->lock);
                zz_cnd_broadcast(&ch->cond);
                zz_mtx_unlock(&ch->lock);
            }
            *err = 0;
            return zz_unit();
        }
    }
    int wspill = __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) > 0
        || __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
    if (wspill) zz_cnd_signal(&ch->cond);
    zz_mtx_unlock(&ch->lock);
    *err = 0;
    return zz_unit();
}

zz_value zz_chan_recv_batch(zz_value chan, zz_value n, int *err) {
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    if (n.tag != ZZ_INT) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    size_t want = (size_t)n.i;
    if (want == 0) { *err = 0; return zz_array_new(); }
    zz_value out = zz_array_new();
    if (out.tag != ZZ_ARRAY || !out.arr) { *err = 1; return zz_unit(); }
    // Lock-free fast path: pop up to `want` from the ring. Gated on zero
    // green waiters (B4): a registered waiter must observe every value, so
    // lock-free takes stop while one exists — otherwise recv_batch can
    // dequeue a value a waiter should receive and strand it (lost wakeup).
    if (__atomic_load_n(&ch->green_waiters, __ATOMIC_ACQUIRE) == 0) {
        while (out.arr->len < want) {
            zz_value v;
            if (!zz_ring_try_dequeue(ch, &v)) break;
            zz_array_push(out.arr, v);
        }
        if (out.arr->len == want) { *err = 0; return out; }
    }
    // Slow path: drain spill (older), then ring, under one mutex.
    zz_mtx_lock(&ch->lock);
    while (out.arr->len < want && ch->len > 0) {
        zz_array_push(out.arr, ch->queue[ch->head]);
        ch->head = (ch->head + 1) % ch->cap;
        ch->len--;
        __atomic_sub_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
    }
    while (out.arr->len < want) {
        zz_value v;
        if (!zz_ring_try_dequeue(ch, &v)) break;
        zz_array_push(out.arr, v);
    }
    zz_mtx_unlock(&ch->lock);
    *err = 0;
    return out;
}

zz_value zz_chan_try_recv(zz_value chan, int *err) {
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    zz_value v;
    // Fast path: zero spill count means every queued value sits in the
    // ring in FIFO order — a lock-free pop is exactly ordered. Gated on
    // zero green waiters like the other fast paths (a registered waiter
    // must observe every value).
    if (__atomic_load_n(&ch->green_waiters, __ATOMIC_ACQUIRE) == 0
        && __atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE) == 0
        && zz_ring_try_dequeue(ch, &v)) {
        *err = 0;
        return zz_variant_some(v);
    }
    zz_mtx_lock(&ch->lock);
    // Spill first (older), then the ring — same order as recv.
    if (ch->len > 0) {
        v = ch->queue[ch->head];
        ch->head = (ch->head + 1) % ch->cap;
        ch->len--;
        __atomic_sub_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        return zz_variant_some(v);
    }
    if (zz_ring_try_dequeue(ch, &v)) {
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        return zz_variant_some(v);
    }
    zz_mtx_unlock(&ch->lock);
    // Match the VM (`chan.try_recv` yields `.none`): return the variant
    // directly instead of signaling through `err` (the call shims drop
    // `err`, which used to turn empty channels into a bare unit).
    *err = 0;
    return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
}

// =====================================================================
//  Green channels: suspendable waiters + direct handoff (Phase B3)
// =====================================================================
// A green miss (empty tiers under `lock`) registers the frame as a
// waiter instead of parking an OS thread. Sends serve queued waiters
// first under the same lock (see `zz_chan_send`) and hand the value
// DIRECTLY into the waiter's frame: task waiters requeue onto the
// executor (zero futexes), thread waiters get one broadcast.
//
// Airtightness (no lost wakeup): waiter registration (verify-empty +
// register) and the sender's decision (serve-waiter vs enqueue) both
// run under `ch->lock`, so the two are mutually ordered — either the
// waiter sees the value (no suspend) or the sender sees the waiter
// (handoff). A lock-free send-side pre-check would leave an unordered
// hole (stale-zero count vs late registration + early publish).

#define ZZ_GWAIT_POOL_CAP 32

static zz_green_waiter *zz_gwait_checkout(zz_chan *ch) {
    zz_green_waiter *w = ch->gwait_pool;
    if (w) {
        ch->gwait_pool = w->next;
        ch->gwait_pool_n--;
    } else {
        w = (zz_green_waiter *)malloc(sizeof(zz_green_waiter));
        if (!w) {
            fprintf(stderr, "zz: out of memory (green waiter)\n");
            exit(1);
        }
    }
    return w;
}

static void zz_gwait_recycle(zz_chan *ch, zz_green_waiter *w) {
    if (ch->gwait_pool_n < ZZ_GWAIT_POOL_CAP) {
        w->next = ch->gwait_pool;
        ch->gwait_pool = w;
        ch->gwait_pool_n++;
    } else {
        free(w);
    }
}

// Remove a just-registered waiter that was never exposed to any sender:
// the caller holds `ch->lock` continuously since registration, so the
// node is still queued and no handoff could have touched it. Matched by
// frame (the caller only kept `fr`). Used by the register-then-recheck
// path when a value turns up in the tiers after all (no suspend after
// all — frame state untouched).
static void zz_gwait_unregister_tail(zz_chan *ch, zz_task_frame *fr) {
    // Find our node by frame identity (defensive walk: the tail invariant
    // above should always hold, but position is never trusted).
    zz_green_waiter *prev = NULL;
    zz_green_waiter *w = ch->gwait_head;
    while (w && w->frame != fr) {
        prev = w;
        w = w->next;
    }
    if (!w) {
        // Not queued (should be impossible — see above). Bail without
        // touching counts: the waiter still owns the frame's future.
        return;
    }
    if (prev) {
        prev->next = w->next;
        if (ch->gwait_tail == w) ch->gwait_tail = prev;
    } else {
        ch->gwait_head = w->next;
        if (ch->gwait_tail == w) ch->gwait_tail = NULL;
    }
    __atomic_sub_fetch(&ch->green_waiters, 1, __ATOMIC_RELEASE);
    zz_gwait_recycle(ch, w);
}

// Pop the oldest waiter and deposit an owned value into its frame.
// Caller holds `ch->lock`. Returns 1 when a waiter was served (node
// recycled, count decremented); 0 when the queue is empty. Waking (task
// requeue / condvar broadcast) happens AFTER unlock, by the caller.
static int zz_chan_handoff_locked(
    zz_chan *ch, zz_value v, zz_task_t *task_out, int *is_task_out)
{
    zz_green_waiter *w = ch->gwait_head;
    if (!w) return 0;
    ch->gwait_head = w->next;
    if (!ch->gwait_head) ch->gwait_tail = NULL;
    __atomic_sub_fetch(&ch->green_waiters, 1, __ATOMIC_RELEASE);
    w->frame->value = v;
    w->frame->has_value = 1;
    *is_task_out = w->is_task;
    if (w->is_task) {
        task_out->fn = w->fn;
        task_out->join = w->join;
        task_out->frame = w->frame;
    }
    zz_gwait_recycle(ch, w);
    return 1;
}

// Register the frame as a waiter. Caller holds `ch->lock` and has
// verified both tiers empty. Returns 1 when the caller must suspend
// (task waiter: frame queued, `suspended` set); 0 when the caller must
// park the thread instead (sync frame, or degenerate task state).
static int zz_chan_wait_register(zz_chan *ch, zz_task_frame *fr) {
    zz_green_waiter *w = zz_gwait_checkout(ch);
    w->next = NULL;
    w->frame = fr;
    w->join = NULL;
    w->is_task = 0;
    if (fr->is_task && zz_current_task) {
        w->fn = zz_current_task->fn;
        w->join = zz_current_task->join;
        w->is_task = 1;
    }
    if (ch->gwait_tail) {
        ch->gwait_tail->next = w;
    } else {
        ch->gwait_head = w;
    }
    ch->gwait_tail = w;
    __atomic_add_fetch(&ch->green_waiters, 1, __ATOMIC_ACQ_REL);
    return w->is_task;
}

zz_value zz_chan_recv_green(zz_value chan, zz_task_frame *fr, int resume_id, int *err) {
    // No frame (sync call outside any task): degrade to the blocking
    // call — the thread parks, which is always correct.
    if (!fr) {
        zz_value r = zz_chan_recv(chan, err);
        zz_suspend_verdict = 0;
        return r;
    }
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    zz_value v;
    // Fast path first (same exactness rule as the blocking call). Gated
    // on zero queued green waiters: a registered waiter must observe every
    // value, so lock-free takes stop while one exists — otherwise a racing
    // take can strand values behind a waiter at sender exhaustion (lost
    // wakeup — a waiter suspended with values sitting in the ring that no
    // future send will ever hand off).
    if (__atomic_load_n(&ch->green_waiters, __ATOMIC_ACQUIRE) == 0
        && __atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE) == 0
        && zz_ring_try_dequeue(ch, &v)) {
        *err = 0;
        zz_suspend_verdict = 0;
        return v;
    }
    zz_mtx_lock(&ch->lock);
    if (ch->len > 0) {
        v = ch->queue[ch->head];
        ch->head = (ch->head + 1) % ch->cap;
        ch->len--;
        __atomic_sub_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        zz_suspend_verdict = 0;
        return v;
    }
    if (zz_ring_try_dequeue(ch, &v)) {
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        zz_suspend_verdict = 0;
        return v;
    }
    // Miss: suspend (task) or park (sync) until a send hands off.
    // Register-then-recheck under this same lock: a lock-free racing
    // consumer may have beaten our ring CAS above while values remained,
    // so re-examine both tiers AFTER registering. Either we take a value
    // (unregister, no suspend) or both tiers are truly empty — and any
    // LATER send then sees our waiter under this same lock and hands off.
    // This closes the lost-wakeup hole where a waiter slept behind values
    // stranded in the ring at sender exhaustion.
    fr->resume = resume_id;
    if (zz_chan_wait_register(ch, fr)) {
        if (ch->len > 0) {
            v = ch->queue[ch->head];
            ch->head = (ch->head + 1) % ch->cap;
            ch->len--;
            __atomic_sub_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
            zz_gwait_unregister_tail(ch, fr);
            zz_mtx_unlock(&ch->lock);
            *err = 0;
            zz_suspend_verdict = 0;
            return v;
        }
        if (zz_ring_try_dequeue(ch, &v)) {
            zz_gwait_unregister_tail(ch, fr);
            zz_mtx_unlock(&ch->lock);
            *err = 0;
            zz_suspend_verdict = 0;
            return v;
        }
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        zz_suspend_verdict = 1;
        return zz_unit();
    }
    // Sync frame: park the thread until a send hands off (value lands in
    // `fr` under this same lock). Same register-then-recheck discipline as
    // the task branch above: re-examine both tiers now that our own
    // registration gates every lock-free taker, so the park below can only
    // begin with both tiers truly empty. Helping applies after that (audit
    // CRITICAL-1): a worker parked with owned deque work strands it, so
    // help first and only sleep while announced. A handoff landing
    // between recheck and announce is still exact — the value sits in
    // `fr->has_value`, which the wait predicate rechecks under the lock.
    if (ch->len > 0) {
        v = ch->queue[ch->head];
        ch->head = (ch->head + 1) % ch->cap;
        ch->len--;
        __atomic_sub_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
        zz_gwait_unregister_tail(ch, fr);
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        zz_suspend_verdict = 0;
        return v;
    }
    if (zz_ring_try_dequeue(ch, &v)) {
        zz_gwait_unregister_tail(ch, fr);
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        zz_suspend_verdict = 0;
        return v;
    }
    for (;;) {
        if (fr->has_value) break;
        zz_mtx_unlock(&ch->lock);
        if (zz_worker_help_once()) {
            zz_mtx_lock(&ch->lock);
            continue;
        }
        zz_mtx_lock(&ch->lock);
        if (fr->has_value) break;
        __atomic_add_fetch(&ch->gparked, 1, __ATOMIC_ACQ_REL);
        while (!fr->has_value) {
            zz_cnd_wait(&ch->cond, &ch->lock);
        }
        __atomic_sub_fetch(&ch->gparked, 1, __ATOMIC_ACQ_REL);
        break;
    }
    fr->has_value = 0;
    v = fr->value;
    zz_mtx_unlock(&ch->lock);
    *err = 0;
    return v;
}
// Wake one green sender parked on a full channel: dequeue it from the
// send-waiter list and enqueue the task to retry `zz_chan_send_green`.
// Caller holds NO lock on entry; takes `ch->lock` internally.
static void zz_chan_wake_sender(zz_chan *ch) {
    zz_mtx_lock(&ch->lock);
    zz_green_waiter *w = ch->swait_head;
    if (!w) {
        zz_mtx_unlock(&ch->lock);
        return;
    }
    ch->swait_head = w->next;
    if (!ch->swait_head) ch->swait_tail = NULL;
    __atomic_sub_fetch(&ch->swait_count, 1, __ATOMIC_RELEASE);
    zz_mtx_unlock(&ch->lock);
    if (w->is_task) {
        zz_task_t t = { .fn = w->fn, .join = w->join, .frame = w->frame };
        zz_gwait_recycle(ch, w);
        zz_enqueue_task(t);
    } else {
        zz_gwait_recycle(ch, w);
        // Sync-frame sender: it is parked on cond, not in this list.
        // Wake via condvar.
        zz_mtx_lock(&ch->lock);
        zz_cnd_signal(&ch->cond);
        zz_mtx_unlock(&ch->lock);
    }
}

// `zz_chan_send_green` — green send entry point used by lowered
// `std.chan.send` when a suspendable frame exists. Same logic as
// `zz_chan_send` but on spill-full → suspend via sender registration,
// trampoline parks task; a recv drain requeues → re-executes → retries.
zz_value zz_chan_send_green(zz_value chan, zz_value val, zz_task_frame *fr,
                            int resume_id, int *err) {
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    zz_value owned;
    if (val.tag == ZZ_INT || val.tag == ZZ_FLOAT || val.tag == ZZ_BOOL
        || val.tag == ZZ_UNIT) {
        owned = val;
    } else {
        owned = zz_value_dup(val);
    }
    zz_mtx_lock(&ch->lock);
    {
        zz_task_t wt;
        int wis_task = 0;
        if (zz_chan_handoff_locked(ch, owned, &wt, &wis_task)) {
            int gparked =
                __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
            zz_mtx_unlock(&ch->lock);
            if (wis_task && !zz_handoff_run_inline(wt)) zz_enqueue_task(wt);
            if (gparked) {
                zz_mtx_lock(&ch->lock);
                zz_cnd_broadcast(&ch->cond);
                zz_mtx_unlock(&ch->lock);
            }
            *err = 0;
            return zz_unit();
        }
    }
    if (zz_ring_try_enqueue(ch, owned)) {
        int wake = __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) > 0;
        zz_mtx_unlock(&ch->lock);
        if (wake) {
            zz_mtx_lock(&ch->lock);
            zz_cnd_signal(&ch->cond);
            zz_mtx_unlock(&ch->lock);
        }
        *err = 0;
        return zz_unit();
    }
    // Spill queue bounded: once full, suspend the green sender.
    if (__atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE)
        >= ch->spill_cap) {
        // Register as a send waiter, then re-check (a concurrent recv may
        // have drained). Register-then-recheck closes the lost-wakeup hole.
        zz_green_waiter *w = zz_gwait_checkout(ch);
        w->next = NULL;
        w->frame = fr;
        w->join = NULL;
        w->is_task = fr->is_task && zz_current_task;
        if (w->is_task) {
            w->fn = zz_current_task->fn;
            w->join = zz_current_task->join;
        }
        if (ch->swait_tail) {
            ch->swait_tail->next = w;
        } else {
            ch->swait_head = w;
        }
        ch->swait_tail = w;
        __atomic_add_fetch(&ch->swait_count, 1, __ATOMIC_ACQ_REL);
        // Re-check: a recv between our spill-full read and registration.
        if (__atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE) < ch->spill_cap) {
            // Room opened: dequeue ourselves, spill, no suspend.
            ch->swait_head = w->next;
            if (!ch->swait_head) ch->swait_tail = NULL;
            __atomic_sub_fetch(&ch->swait_count, 1, __ATOMIC_RELEASE);
            zz_gwait_recycle(ch, w);
            // Grow the spill buffer before writing (cap starts at 16).
            if (ch->len == ch->cap) {
                size_t new_cap = ch->cap * 2;
                zz_value *new_queue = (zz_value *)malloc(sizeof(zz_value) * new_cap);
                if (!new_queue) { zz_mtx_unlock(&ch->lock); *err = 1; return zz_unit(); }
                for (size_t j = 0; j < ch->len; j++)
                    new_queue[j] = ch->queue[(ch->head + j) % ch->cap];
                free(ch->queue);
                ch->queue = new_queue;
                ch->cap = new_cap;
                ch->head = 0;
                ch->tail = ch->len;
            }
            ch->queue[ch->tail] = owned;
            ch->tail = (ch->tail + 1) % ch->cap;
            ch->len++;
            __atomic_add_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
            zz_mtx_unlock(&ch->lock);
            *err = 0;
            zz_suspend_verdict = 0;
            return zz_unit();
        }
        fr->resume = resume_id;
        zz_mtx_unlock(&ch->lock);
        *err = 0;
        zz_suspend_verdict = 1;
        return zz_unit();
    }
    // Grow the spill buffer before writing (cap starts at 16).
    if (ch->len == ch->cap) {
        size_t new_cap = ch->cap * 2;
        zz_value *new_queue = (zz_value *)malloc(sizeof(zz_value) * new_cap);
        if (!new_queue) { zz_mtx_unlock(&ch->lock); *err = 1; return zz_unit(); }
        for (size_t j = 0; j < ch->len; j++)
            new_queue[j] = ch->queue[(ch->head + j) % ch->cap];
        free(ch->queue);
        ch->queue = new_queue;
        ch->cap = new_cap;
        ch->head = 0;
        ch->tail = ch->len;
    }
    ch->queue[ch->tail] = owned;
    ch->tail = (ch->tail + 1) % ch->cap;
    ch->len++;
    __atomic_add_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
    int wspill = __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) > 0
        || __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
    if (wspill) zz_cnd_signal(&ch->cond);
    zz_mtx_unlock(&ch->lock);
    *err = 0;
    return zz_unit();
}
// `zz_chan_try_send` — non-blocking send. Enqueues to ring or spill;
// errors when spill is full. Never parks or suspends.
zz_value zz_chan_try_send(zz_value chan, zz_value val, int *err) {
    if (chan.tag != ZZ_CHAN) { *err = 1; return zz_unit(); }
    zz_chan *ch = chan.chan;
    zz_value owned;
    if (val.tag == ZZ_INT || val.tag == ZZ_FLOAT || val.tag == ZZ_BOOL
        || val.tag == ZZ_UNIT) {
        owned = val;
    } else {
        owned = zz_value_dup(val);
    }
    zz_mtx_lock(&ch->lock);
    {
        zz_task_t wt;
        int wis_task = 0;
        if (zz_chan_handoff_locked(ch, owned, &wt, &wis_task)) {
            int gparked =
                __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
            zz_mtx_unlock(&ch->lock);
            if (wis_task && !zz_handoff_run_inline(wt)) zz_enqueue_task(wt);
            if (gparked) {
                zz_mtx_lock(&ch->lock);
                zz_cnd_broadcast(&ch->cond);
                zz_mtx_unlock(&ch->lock);
            }
            *err = 0;
            return zz_unit();
        }
    }
    if (zz_ring_try_enqueue(ch, owned)) {
        int wake = __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) > 0;
        zz_mtx_unlock(&ch->lock);
        if (wake) {
            zz_mtx_lock(&ch->lock);
            zz_cnd_signal(&ch->cond);
            zz_mtx_unlock(&ch->lock);
        }
        *err = 0;
        return zz_unit();
    }
    // Spill queue bounded: error when full (non-blocking opt-in).
    if (__atomic_load_n(&ch->spill_count, __ATOMIC_ACQUIRE)
        >= ch->spill_cap) {
        zz_mtx_unlock(&ch->lock);
        *err = 1;
        return zz_unit();
    }
    // Grow the spill buffer before writing (cap starts at 16).
    if (ch->len == ch->cap) {
        size_t new_cap = ch->cap * 2;
        zz_value *new_queue = (zz_value *)malloc(sizeof(zz_value) * new_cap);
        if (!new_queue) { zz_mtx_unlock(&ch->lock); *err = 1; return zz_unit(); }
        for (size_t j = 0; j < ch->len; j++)
            new_queue[j] = ch->queue[(ch->head + j) % ch->cap];
        free(ch->queue);
        ch->queue = new_queue;
        ch->cap = new_cap;
        ch->head = 0;
        ch->tail = ch->len;
    }
    ch->queue[ch->tail] = owned;
    ch->tail = (ch->tail + 1) % ch->cap;
    ch->len++;
    __atomic_add_fetch(&ch->spill_count, 1, __ATOMIC_RELEASE);
    int wspill = __atomic_load_n(&ch->sleepers, __ATOMIC_ACQUIRE) > 0
        || __atomic_load_n(&ch->gparked, __ATOMIC_ACQUIRE) > 0;
    if (wspill) zz_cnd_signal(&ch->cond);
    zz_mtx_unlock(&ch->lock);
    *err = 0;
    return zz_unit();
}

// =====================================================================
//  M:N task executor (Phase B2)
// =====================================================================
// Fixed worker pool (one per CPU) with Chase–Lev work-stealing deques,
// a global injector for main-thread spawns, and park-token sleeping —
// a direct C port of the VM executor's proven design. Spawning enqueues
// (~1µs) instead of creating a pthread (~40µs); tasks multiplex onto a
// few OS threads. Overflow past fixed deque capacity spills to the
// injector (same two-tier spirit as the channel ring).
//
// Workers never block without replacement: any blocking wait on a
// worker thread (channel recv, task join) tops up a replacement worker
// first, so throughput never collapses. Top-up workers carry private
// deques and steal like everyone else, but are never stolen from
// (their work is always theirs to run) — again mirroring the VM.

#define ZZ_DEQUE_CAP 4096
#define ZZ_DEQUE_MASK (ZZ_DEQUE_CAP - 1)

// One unit of work: see the full definition ahead of the channel
// section (needed early by the green handoff paths).
// (B3 suspendable frame `frame`: heap, owned by the task.)

// Chase–Lev work-stealing deque: the owner pushes/pops the bottom
// (lock-free fast path); thieves steal the top via CAS. Fixed capacity
// with injector spillover (never reallocates under thieves — the ABA
// class the VM pool designs avoid by the same rule).
typedef struct {
    zz_task_t *buf;   // ZZ_DEQUE_CAP slots, owner-written
    size_t top;       // __atomic: steal end
    size_t bottom;    // owner end (plain owner access + fences)
} zz_deque_t;

// 1 when running on an executor worker (set per thread): blocking waits
// top up a replacement before parking so throughput never collapses.
static __thread int zz_is_worker = 0;

typedef struct {
    zz_deque_t *deques;     // one per founding worker (fixed at init)
    size_t nworkers;
    // Global injector: main-thread spawns + deque overflow. Mutex-guarded
    // (spawns are rarer than steals; one uncontended lock ~25ns).
    zz_mtx_t inj_lock;
    zz_cnd_t inj_cond;
    zz_task_t *inj_buf;
    size_t inj_len; // __atomic: stealers pre-check this lock-free (see below)
    size_t inj_cap;
    size_t inj_head;
    size_t sleepers;        // __atomic: parked workers (skip wake if 0)
} zz_executor_t;

static zz_executor_t zz_executor;
static zz_once_t zz_executor_once = ZZ_ONCE_INIT;
// This thread's deque (NULL off workers, e.g. the main thread).
static __thread zz_deque_t *zz_local_deque = NULL;
// This thread's steal seed (xorshift64 — no dep, no lock).
static __thread unsigned long long zz_steal_seed = 0;

static unsigned long long zz_next_rand(void) {
    unsigned long long x = zz_steal_seed;
    if (x == 0) x = 0x9E3779B97F4A7C15ULL;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    zz_steal_seed = x;
    return x;
}

// Owner push: bottom end, no atomics needed (single owner) beyond the
// release store that publishes to thieves.
static void zz_deque_push(zz_deque_t *dq, zz_task_t task) {
    size_t bottom = dq->bottom;
    dq->buf[bottom & ZZ_DEQUE_MASK] = task;
    __atomic_store_n(&dq->bottom, bottom + 1, __ATOMIC_RELEASE);
}

// Owner pop: LIFO hot path. Returns 1 with the task, 0 when empty.
//
// `bottom` writes are atomic stores (relaxed): thieves read `bottom`
// atomically, and mixing plain writes with atomic reads is a formal data
// race (TSan-flagged) even though the protocol's real ordering comes from
// the fence + top CAS below. Relaxed stores compile to the same single
// instruction on every target — zero cost, fully defined.
static int zz_deque_pop(zz_deque_t *dq, zz_task_t *out) {
    size_t bottom = __atomic_load_n(&dq->bottom, __ATOMIC_RELAXED);
    if (bottom == 0) return 0;
    bottom--;
    __atomic_store_n(&dq->bottom, bottom, __ATOMIC_RELAXED);
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    size_t top = __atomic_load_n(&dq->top, __ATOMIC_RELAXED);
    if (top > bottom) {
        // Empty (a thief took the last one): restore and report empty.
        __atomic_store_n(&dq->bottom, bottom + 1, __ATOMIC_RELAXED);
        return 0;
    }
    *out = dq->buf[bottom & ZZ_DEQUE_MASK];
    if (top == bottom) {
        // Single element: race thieves for it via CAS.
        size_t expect = top;
        if (!__atomic_compare_exchange_n(&dq->top, &expect, top + 1, 0,
                                         __ATOMIC_ACQ_REL, __ATOMIC_RELAXED)) {
            // Lost: a thief won it. Restore and report empty.
            __atomic_store_n(&dq->bottom, bottom + 1, __ATOMIC_RELAXED);
            return 0;
        }
    }
    return 1;
}

// Steal one task from the top (FIFO — oldest first, the right victim
// choice: big subtrees migrate, small continuations stay local).
// Returns 1 on success, 0 when empty or on a lost CAS race (caller
// moves to the next victim; the next round retries).
static int zz_deque_steal(zz_deque_t *dq, zz_task_t *out) {
    size_t top = __atomic_load_n(&dq->top, __ATOMIC_ACQUIRE);
    __atomic_thread_fence(__ATOMIC_SEQ_CST);
    size_t bottom = __atomic_load_n(&dq->bottom, __ATOMIC_ACQUIRE);
    if (top >= bottom) return 0;
    *out = dq->buf[top & ZZ_DEQUE_MASK];
    size_t expect = top;
    return __atomic_compare_exchange_n(&dq->top, &expect, top + 1, 0,
                                       __ATOMIC_ACQ_REL, __ATOMIC_RELAXED)
        ? 1
        : 0;
}

// Injector push (main-thread spawns, deque overflow): one mutex, plus a
// sleeper wake when someone sleeps (skipped entirely when nobody does).
static void zz_injector_push(zz_task_t task) {
    zz_executor_t *ex = &zz_executor;
    zz_mtx_lock(&ex->inj_lock);
    size_t ilen = __atomic_load_n(&ex->inj_len, __ATOMIC_RELAXED);
    if (ilen == ex->inj_cap) {
        size_t new_cap = ex->inj_cap == 0 ? 64 : ex->inj_cap * 2;
        zz_task_t *nb =
            (zz_task_t *)realloc(ex->inj_buf, new_cap * sizeof(zz_task_t));
        if (!nb) {
            fprintf(stderr, "zz: out of memory (injector)\n");
            exit(1);
        }
        // Linearize any wrap before growing.
        if (ex->inj_head != 0) {
            zz_task_t *tmp =
                (zz_task_t *)malloc(ilen * sizeof(zz_task_t));
            if (!tmp) {
                fprintf(stderr, "zz: out of memory (injector)\n");
                exit(1);
            }
            for (size_t i = 0; i < ilen; i++) {
                tmp[i] = nb[(ex->inj_head + i) % ex->inj_cap];
            }
            for (size_t i = 0; i < ilen; i++) nb[i] = tmp[i];
            free(tmp);
        }
        ex->inj_buf = nb;
        ex->inj_cap = new_cap;
        ex->inj_head = 0;
    }
    ex->inj_buf[(ex->inj_head + ilen) % ex->inj_cap] = task;
    __atomic_store_n(&ex->inj_len, ilen + 1, __ATOMIC_RELEASE);
    // Wake one sleeper per push (round-robin thundering is pointless for
    // a single task); skipped when nobody sleeps.
    int wake = __atomic_load_n(&ex->sleepers, __ATOMIC_ACQUIRE) > 0;
    zz_mtx_unlock(&ex->inj_lock);
    if (wake) {
        zz_mtx_lock(&ex->inj_lock);
        zz_cnd_signal(&ex->inj_cond);
        zz_mtx_unlock(&ex->inj_lock);
    }
}

// Injector pop-from-front for stealers. Returns 1 on success.
//
// Lock-free empty pre-check: workers probe the injector on every 16th
// spin iteration, and a mutex around every probe collapses under a spawn
// burst (the pusher's lock ping-pongs between 5 cores, inflating each
// spawn by microseconds). The length is atomic: zero means provably empty
// (a push publishes the task before bumping the count, so a zero read
// cannot miss a task), non-zero falls through to the locked pop which
// re-verifies. A stale-zero read only delays discovery by one spin
// iteration — progress is never lost.
static int zz_injector_steal(zz_task_t *out) {
    zz_executor_t *ex = &zz_executor;
    if (__atomic_load_n(&ex->inj_len, __ATOMIC_ACQUIRE) == 0) return 0;
    int got = 0;
    zz_mtx_lock(&ex->inj_lock);
    size_t ilen = __atomic_load_n(&ex->inj_len, __ATOMIC_RELAXED);
    if (ilen > 0) {
        *out = ex->inj_buf[ex->inj_head];
        ex->inj_head = (ex->inj_head + 1) % ex->inj_cap;
        __atomic_store_n(&ex->inj_len, ilen - 1, __ATOMIC_RELAXED);
        got = 1;
    }
    zz_mtx_unlock(&ex->inj_lock);
    return got;
}

// Route a task: the current worker's local deque (LIFO warmth — the
// thread that made progress very likely runs it next) when on a worker,
// else the global injector. Deque overflow spills to the injector.
static void zz_enqueue_task(zz_task_t task) {
    if (zz_local_deque != NULL) {
        zz_deque_t *dq = zz_local_deque;
        size_t bottom = dq->bottom;
        size_t top = __atomic_load_n(&dq->top, __ATOMIC_ACQUIRE);
        if (bottom - top < ZZ_DEQUE_CAP) {
            zz_deque_push(dq, task);
            // A parked worker never sees a local push (it sleeps on the
            // injector condvar) — wake one so the task can't strand on
            // this deque while its owner is parked. Skipped when nobody
            // sleeps (the hot steady state): one atomic load. The signal
            // goes out under `inj_lock` so it is airtight against the
            // park path's verify-then-wait (same discipline as the
            // injector push below): publish happens-before the lock, and
            // the parker verifies every sibling deque while holding it.
            if (__atomic_load_n(&zz_executor.sleepers, __ATOMIC_ACQUIRE)
                > 0) {
                zz_mtx_lock(&zz_executor.inj_lock);
                zz_cnd_signal(&zz_executor.inj_cond);
                zz_mtx_unlock(&zz_executor.inj_lock);
            }
            return;
        }
        // Full: spill to the injector (rare — 4096 deep per worker).
    }
    zz_injector_push(task);
}

// One steal round over founding-worker siblings only (lock-free CAS;
// never touches the injector lock — safe to call while holding
// `inj_lock`, unlike the full round below).
static int zz_steal_siblings(zz_task_t *out) {
    zz_executor_t *ex = &zz_executor;
    size_t n = ex->nworkers;
    if (n == 0) return 0;
    size_t start = (size_t)(zz_next_rand() % n);
    for (size_t k = 0; k < n; k++) {
        if (zz_deque_steal(&ex->deques[(start + k) % n], out)) return 1;
    }
    return 0;
}

// One steal round: random-victim siblings first (cache-hot
// continuations stay local), then the injector (fresh bursts).
// Takes `inj_lock` via the injector — NEVER call while holding it.
static int zz_steal_round(zz_task_t *out) {
    if (zz_steal_siblings(out)) return 1;
    return zz_injector_steal(out);
}

// Run one task: call the closure (Unit-seated, like the VM worker
// setup), publish the outcome, free the context.
// Trampoline: run one task to completion OR to its first suspend point.
// Green closures execute with the task frame on TLS; a suspend returns
// through the closure (frame queued in a channel/join waiter list) and
// the worker immediately continues with other work — no thread parked,
// no top-up needed. Completion publishes the result (serving green join
// waiters by direct handoff first), then frees the closure snapshot and
// the frame.
void zz_task_join_complete(zz_task_join *join, zz_value result);

static void zz_run_task(zz_task_t task) {
    zz_value unit_arg = zz_unit();
    zz_value args[1] = {unit_arg};
    int green =
        task.fn.tag == ZZ_NATIVE && zz_closure_is_green(task.fn);
    if (!green) {
        // Hygiene: a stale task frame must not leak into sync-called
        // green closures reachable from this non-green frame (they are
        // invoked through `zz_call_closure`, which clears TLS — this
        // belt-and-braces NULL keeps the raw trampoline path identical).
        // Keep `zz_current_task` set so `panic`/`fail` inside the task
        // returns an error result through `task.join` instead of killing
        // the whole process (VM parity).
        zz_task_frame *saved_fr = zz_current_frame;
        zz_task_t *saved_task = zz_current_task;
        zz_current_frame = NULL;
        zz_current_task = &task;
        zz_value result = zz_call_closure_raw(task.fn, args, 1);
        zz_current_frame = saved_fr;
        zz_current_task = saved_task;
        zz_task_join_complete(task.join, result);
        // Free the dup'd closure snapshot (owned by this execution).
        if (task.fn.tag == ZZ_NATIVE) {
            zz_closure_release_rep(task.fn);
        } else {
            zz_release(&task.fn);
        }
        return;
    }
    // First-ever run: no frame yet means the green context hasn't been
    // created. Allocate the frame BEFORE taking `fr` — `fr->is_task = 1`
    // below dereferences it, so it must be non-NULL on the first run.
    int first_run = (task.frame == NULL);
    if (!task.frame) task.frame = zz_frame_new();
    zz_task_frame *fr = task.frame;
    fr->is_task = 1;
    // Every run starts live: a recycled worker thread may carry a stale
    // suspend verdict from an earlier task. Only an actual suspend during
    // THIS run may set it (green entries do so before returning).
    zz_suspend_verdict = 0;
    zz_task_frame *saved_fr = zz_current_frame;
    zz_task_t *saved_task = zz_current_task;
    zz_current_frame = fr;
    zz_current_task = &task;
    zz_value result = zz_call_closure_raw(task.fn, args, 1);
    zz_current_frame = saved_fr;
    zz_current_task = saved_task;
    // Verdict is thread-local: a resuming run on another thread cannot
    // corrupt this run's unwind that it legitimately overlaps (the
    // waiter queue owns the continuation from handoff on).
    if (zz_green_suspended()) {
        if (first_run && fr->resume == 0) {
            // Context-setup suspend only (no real resume point reached):
            // run again to execute the body and complete. The second run
            // resumes from the top with context already set up, so it does
            // NOT re-suspend on setup. A real suspend — even on the first
            // run — sets `fr->resume` to a label and MUST NOT be re-run
            // here: that would jump to the resume label before a value was
            // delivered and read uninitialized cells.
            zz_value result2 = zz_call_closure_raw(task.fn, args, 1);
            if (!zz_green_suspended()) {
                zz_task_join_complete(task.join, result2);
                zz_release(&result2);
            } else {
                // Still suspended — the task stays in the channel/join
                // waiter list; a sender or joiner will enqueue it when it
                // wakes it. Do NOT re-enqueue here: that would leave the
                // task in both the waiter list and the executor queue, and
                // an inline handoff that completes the task would free its
                // frame while a queued copy awaits a second (double-free)
                // run. (Found via ASan: double-free in zz_frame_free.)
                return;
            }
        } else {
            // Mid-body suspend: the task stays in the channel/join waiter
            // list; a sender or joiner will enqueue it when it wakes it.
            // Do NOT re-enqueue here — same double-free reason as above.
            return;
        }
    } else {
        zz_task_join_complete(task.join, result);
        zz_release(&result);
    }
    if (task.fn.tag == ZZ_NATIVE) {
        zz_closure_release_rep(task.fn);
    } else {
        zz_release(&task.fn);
    }
    zz_frame_free(task.frame);
}

// Direct worker handoff: the synchronous-resume half of a channel/join
// handoff. Bypasses the executor queue (no deque push, no steal, no
// thread hop) by running the waiter NOW on the sender's thread.
//
// Why this is safe:
// - `zz_run_task` saves/restores the TLS frame+task around the run, so a
//   sender that is itself a running task resumes undisturbed.
// - Every green entry sets the thread-local suspend verdict before
//   returning, and the inline runner saves/restores it, so the inline run
//   cannot clobber the sender's own verdict: the sender's next blocking
//   call re-establishes it before anything reads it (`send` itself never
//   touches the verdict).
// - No locks are held at any call site (handoff runs after unlock), so no
//   lock ordering is introduced.
// - Stack growth is bounded by ZZ_HANDOFF_MAX_DEPTH: each inline level
//   runs to its next suspend or to completion before returning, and past
//   the cap the caller queues instead (0 = queue it).
#define ZZ_HANDOFF_MAX_DEPTH 8

static int zz_handoff_run_inline(zz_task_t task) {
    if (zz_handoff_depth >= ZZ_HANDOFF_MAX_DEPTH) return 0;
    zz_handoff_depth++;
    // Verdict save/restore (audit MAJOR-1): an inlined waiter that
    // re-suspends leaves verdict=1 on this thread's TLS. Without restoring,
    // a green sender that returns without another green entry would look
    // suspended to the trampoline, which would drop its completion (lost
    // join result + leaked frame/rep). The sender's own verdict is
    // meaningless mid-`send` — only the trampoline reads it.
    int saved_depth = zz_handoff_depth;
    int saved_verdict = zz_suspend_verdict;
    zz_handoff_depth++;
    zz_run_task(task);
    zz_handoff_depth--;
    // Restore the verdict only if the nesting is balanced: a nested inline
    // run between the save and this restore clobbers the thread-local
    // verdict, and an unconditional restore here would reinstall a stale
    // verdict=1, making the trampoline drop the sender's completion (lost
    // join result + leaked frame/rep). Stack-disciplined restore guards
    // that (B11).
    if (zz_handoff_depth == saved_depth) {
        zz_suspend_verdict = saved_verdict;
    }
    return 1;
}

// Helping (audit CRITICAL-1 fix): a worker about to park in a blocking
// wait runs one pending task from its OWN deque instead and reports 1 so
// the caller rechecks its predicate. Parked owners strand deque work no
// thief can reach (top-up deques are never stolen from by design);
// draining it here keeps that work moving while the waiter still polls
// its own predicate every round. Returns 0 when the deque is empty
// (caller parks normally) or past the nesting cap (caller parks —
// graceful degradation for absurd blocking-nesting depths, documented in
// threading.md).
//
// Own-deque ONLY — never steals (audit follow-up): stealing while holding
// a blocked task buries dependency order under the run. A total-order
// chain (au4) distributed across nested stacks provably stalls that way:
// satisfiable predicates rot mid-stack while tops wait on the
// unsatisfiable, and per-join broadcasts only revisit tops. Own-chain
// nesting is instead inherently forward (a parent buried under its own
// child is revisited when the child completes and unwinds into it), and
// every steal happens from the hold-nothing worker loop, so every parked
// wait is either a revisited top or unwind-reachable. All stealing stays
// in `zz_worker_loop`; helping never touches another deque.
//
// Runs WITHOUT any channel/join lock (callers unlock first): the helped
// task may itself wait on the same channel/join, which re-enters helping
// one level deeper (bounded by ZZ_HELP_MAX_DEPTH).
#define ZZ_HELP_MAX_DEPTH 64

static int zz_worker_help_once(void) {
    if (!zz_is_worker || !zz_local_deque) return 0;
    if (zz_help_depth >= ZZ_HELP_MAX_DEPTH) return 0;
    // Owner pop only (single owner = this thread; racing thieves use the
    // top CAS — the standard Chase–Lev pairing, same as the worker loop).
    zz_task_t task;
    if (!zz_deque_pop(zz_local_deque, &task)) return 0;
    // Verdict save/restore (same class as MAJOR-1): the helped task may
    // suspend (verdict=1), but the waiter runs a *blocking* call that
    // never reads the verdict — only the trampoline does, after later
    // green entries re-establish whatever this run needs.
    int saved_verdict = zz_suspend_verdict;
    zz_help_depth++;
    zz_run_task(task);
    zz_help_depth--;
    zz_suspend_verdict = saved_verdict;
    return 1;
}

// Publish a task result and serve green join waiters by direct handoff
// (FIFO, shallow value copies — same convention as the blocking path's
// multi-recv aliasing). Old-style condvar sleepers get one signal.
void zz_task_join_complete(zz_task_join *join, zz_value result) {
    zz_mtx_lock(&join->lock);
    join->result = zz_clone(result);
    join->completed = 1;
    zz_green_waiter *w = join->gwait_head;
    join->gwait_head = NULL;
    join->gwait_tail = NULL;
    __atomic_store_n(&join->green_waiters, 0, __ATOMIC_RELEASE);
    // Recycle waiter nodes now (lock-protected pool); requeue + wake
    // after unlock to keep the critical section short.
    zz_task_t *tasks = NULL;
    size_t ntasks = 0;
    size_t cap = 0;
    while (w) {
        zz_green_waiter *next = w->next;
        w->frame->value = zz_clone(result);
        w->frame->has_value = 1;
        if (w->is_task) {
            if (ntasks == cap) {
                size_t ncap = cap == 0 ? 4 : cap * 2;
                zz_task_t *nb =
                    (zz_task_t *)realloc(tasks, ncap * sizeof(zz_task_t));
                if (!nb) {
                    fprintf(stderr, "zz: out of memory (join handoff)\n");
                    exit(1);
                }
                tasks = nb;
                cap = ncap;
            }
            tasks[ntasks].fn = w->fn;
            tasks[ntasks].join = w->join;
            tasks[ntasks].frame = w->frame;
            ntasks++;
        }
        if (join->gwait_pool_n < ZZ_GWAIT_POOL_CAP) {
            w->next = join->gwait_pool;
            join->gwait_pool = w;
            join->gwait_pool_n++;
        } else {
            free(w);
        }
        w = next;
    }
    // Counted wake: waiter-free completions (the fan-in steady state —
    // no joiner registered) skip the broadcast entirely, so each
    // completion pays no futex wake. Airtight by announce-then-verify: a
    // blocking waiter increments `sleepers` before predicating on
    // `completed` under this same lock. Broadcast (not signal): handles
    // are multi-recv by design, so N parked joiners must ALL wake
    // (audit MAJOR-2: a single signal stranded every joiner but one).
    if (__atomic_load_n(&join->sleepers, __ATOMIC_ACQUIRE) > 0) {
        zz_cnd_broadcast(&join->cond);
    }
    zz_mtx_unlock(&join->lock);
    for (size_t i = 0; i < ntasks; i++) {
        // Direct handoff applies to join waiters too: a completion that
        // releases a suspended joiner runs it inline instead of queueing.
        if (!zz_handoff_run_inline(tasks[i])) zz_enqueue_task(tasks[i]);
    }
    free(tasks);
    // Thread-parked green waiters (sync frames) sleep on this same
    // condvar with predicate `fr->has_value`: one signal may not reach
    // them all — broadcast to be exact, but only when any exist
    // (completion is one-shot, so this runs once per join handle).
    if (__atomic_load_n(&join->gparked, __ATOMIC_ACQUIRE) > 0) {
        zz_mtx_lock(&join->lock);
        zz_cnd_broadcast(&join->cond);
        zz_mtx_unlock(&join->lock);
    }
}

// Park more executor capacity: a replacement worker with a private
// deque. Used when a worker must block (channel recv, task join) so
// throughput never collapses. The top-up deque is never stolen from —
// its work is always its own — but it steals from everyone else.
//
// Two gates keep this bounded (unbounded top-up = one immortal
// 1MB-stack thread per blocking wait; the 100k-round-trip latency
// probe alone spawned ~100k threads / ~440MB RSS):
//   1. Parked workers absorb first: if any executor worker is already
//      parked on the injector, it will steal the stranded deque's work
//      — no replacement needed.
//   2. Hard cap: extra workers beyond 4x CPU (clamped to [32, 256])
//      are refused; the blocker then just parks and throughput degrades
//      gracefully instead of OOMing. B3 state machines remove the need
//      for top-up entirely (tasks suspend instead of parking threads).
static size_t zz_topup_count; // __atomic: replacement workers spawned
static size_t zz_topup_cap;   // set once at executor init
static void *zz_worker_loop(void *arg);

static size_t zz_executor_parked(void) {
    return __atomic_load_n(&zz_executor.sleepers, __ATOMIC_ACQUIRE);
}

static void zz_executor_top_up(void) {
    if (zz_executor_parked() > 0) {
        return;
    }
    size_t had =
        __atomic_fetch_add(&zz_topup_count, 1, __ATOMIC_ACQ_REL);
    if (had >= zz_topup_cap) {
        __atomic_sub_fetch(&zz_topup_count, 1, __ATOMIC_ACQ_REL);
        return;
    }
    zz_deque_t *dq = (zz_deque_t *)calloc(1, sizeof(zz_deque_t));
    if (!dq) {
        __atomic_sub_fetch(&zz_topup_count, 1, __ATOMIC_ACQ_REL);
        return;
    }
    dq->buf = (zz_task_t *)calloc(ZZ_DEQUE_CAP, sizeof(zz_task_t));
    if (!dq->buf) {
        free(dq);
        __atomic_sub_fetch(&zz_topup_count, 1, __ATOMIC_ACQ_REL);
        return;
    }
    zz_thrd_t thread;
    if (zz_thrd_create(&thread, zz_worker_loop, dq) == 0) {
        zz_thrd_detach(thread);
    } else {
        free(dq->buf);
        free(dq);
        __atomic_sub_fetch(&zz_topup_count, 1, __ATOMIC_ACQ_REL);
    }
}

static void *zz_worker_loop(void *arg) {
    zz_deque_t *dq = (zz_deque_t *)arg;
    zz_executor_t *ex = &zz_executor;
    zz_local_deque = dq;
    zz_is_worker = 1;
    zz_steal_seed = (unsigned long long)(uintptr_t)dq ^ 0x9E3779B97F4A7C15ULL;
    for (;;) {
        zz_task_t task;
        // Hot spin while work flows: local pop every iteration; sibling
        // + injector steals every 16th. A full steal round hammers shared
        // atomics (and the injector mutex); doing it per PAUSE starves
        // the very threads whose progress we are waiting for. Bounded
        // (~4096 iterations) then park — no CPU burn at rest.
        int found = 0;
        for (int spin = 0; spin < 4096; spin++) {
            if (zz_deque_pop(dq, &task)) {
                found = 1;
                break;
            }
            // Full steal round (incl. injector mutex) every 16th
            // iteration; sibling-only steals between. A full round per
            // PAUSE hammers shared atomics and starves the very threads
            // whose progress we are waiting for.
            int got = ((spin & 15) == 0) ? zz_steal_round(&task)
                                         : zz_steal_siblings(&task);
            if (got) {
                found = 1;
                break;
            }
#if defined(__x86_64__) || defined(__i386__)
            __asm__ volatile("pause");
#elif defined(__aarch64__)
            __asm__ volatile("yield");
#else
            zz_state_yield_guard();
            zz_yield();
#endif
        }
        if (found) {
            zz_run_task(task);
            continue;
        }
        // Cold: announce sleep, re-verify, then sleep on the condvar.
        // Lock ordering: the re-verify below NEVER takes `inj_lock`
        // (sibling steals are pure CAS; the injector is read directly
        // under the held lock). The old code called the full steal round
        // while holding `inj_lock` — self-deadlock on first idle.
        zz_mtx_lock(&ex->inj_lock);
        __atomic_add_fetch(&ex->sleepers, 1, __ATOMIC_ACQ_REL);
        for (;;) {
            if (zz_deque_pop(dq, &task) || zz_steal_siblings(&task)) {
                break;
            }
            if (__atomic_load_n(&ex->inj_len, __ATOMIC_RELAXED) > 0) {
                task = ex->inj_buf[ex->inj_head];
                ex->inj_head = (ex->inj_head + 1) % ex->inj_cap;
                __atomic_sub_fetch(&ex->inj_len, 1, __ATOMIC_RELAXED);
                break;
            }
            // Announce-then-verify: a push landing between the last steal
            // and this park signals the condvar (sleepers > 0), so no
            // wakeup is lost by construction.
            zz_cnd_wait(&ex->inj_cond, &ex->inj_lock);
        }
        zz_mtx_unlock(&ex->inj_lock);
        __atomic_sub_fetch(&ex->sleepers, 1, __ATOMIC_ACQ_REL);
        zz_run_task(task);
    }
    return NULL;
}

static void zz_executor_init(void);
static int get_cpu_count(void);

static void zz_executor_init(void) {
    zz_executor_t *ex = &zz_executor;
#ifdef ZZ_OS_WINDOWS
    size_t n = 4;
#else
    int cpus = get_cpu_count();
    size_t n = cpus > 0 ? (size_t)cpus : 4;
#endif
    if (n < 2) n = 2;
    ex->nworkers = n;
    ex->deques = (zz_deque_t *)calloc(n, sizeof(zz_deque_t));
    if (!ex->deques) {
        fprintf(stderr, "zz: out of memory (executor)\n");
        exit(1);
    }
    for (size_t i = 0; i < n; i++) {
        ex->deques[i].buf =
            (zz_task_t *)calloc(ZZ_DEQUE_CAP, sizeof(zz_task_t));
        if (!ex->deques[i].buf) {
            fprintf(stderr, "zz: out of memory (executor)\n");
            exit(1);
        }
    }
    zz_mtx_init(&ex->inj_lock);
    zz_cnd_init(&ex->inj_cond);
    ex->inj_buf = NULL;
    __atomic_store_n(&ex->inj_len, 0, __ATOMIC_RELAXED);
    ex->inj_cap = 0;
    ex->inj_head = 0;
    __atomic_store_n(&ex->sleepers, 0, __ATOMIC_RELAXED);
    // Top-up cap: 4x founding workers, clamped to [32, 256].
    __atomic_store_n(&zz_topup_count, 0, __ATOMIC_RELAXED);
    size_t cap = n * 4;
    if (cap < 32) cap = 32;
    if (cap > 256) cap = 256;
    __atomic_store_n(&zz_topup_cap, cap, __ATOMIC_RELAXED);
    for (size_t i = 0; i < n; i++) {
        zz_thrd_t thread;
        if (zz_thrd_create(&thread, zz_worker_loop,
                           &ex->deques[i]) != 0) {
            fprintf(stderr, "zz: out of memory (executor thread)\n");
            exit(1);
        }
        zz_thrd_detach(thread);
    }
}

zz_value zz_spawn(zz_value fn, int *err) {
    // Closures lower to ZZ_NATIVE (zz_closure_make); ZZ_FUNC is the
    // legacy named-fn box. Accept both.
    if (fn.tag != ZZ_FUNC && fn.tag != ZZ_NATIVE) { *err = 1; return zz_unit(); }
    // M:N executor (Phase B2): enqueue instead of creating a pthread.
    // Lazily initialized once; workers are detached and live for the
    // process (same lifetime discipline as the old detached threads).
    zz_once(&zz_executor_once, zz_executor_init);
    // Create task join handle.
    zz_task_join *join = (zz_task_join *)malloc(sizeof(zz_task_join));
    if (!join) {
        fprintf(stderr, "zz: out of memory (task join)\n");
        exit(1);
    }
    // Static initialization (assignment, no init call): handles are never
    // destroyed (intentionally leaked, like before), so dynamic init buys
    // nothing — this skips two libc calls per spawn on the hot path.
    ZZ_MTX_SET(&join->lock);
    ZZ_CND_SET(&join->cond);
    join->result = zz_unit();
    join->completed = 0;
    join->consumed = 0;
    join->released = 0;
    join->gwait_head = NULL;
    join->gwait_tail = NULL;
    join->gwait_pool = NULL;
    join->gwait_pool_n = 0;
    __atomic_store_n(&join->green_waiters, 0, __ATOMIC_RELAXED);
    __atomic_store_n(&join->gparked, 0, __ATOMIC_RELAXED);
    __atomic_store_n(&join->sleepers, 0, __ATOMIC_RELAXED);
    zz_task_t task;
    task.fn = zz_value_dup(fn);  // Independent copy for the worker.
    if (task.fn.tag == ZZ_NATIVE && !task.fn.payload) {
        // Dup OOM: null-payload closure. Drop the task (reporting via
        // err) rather than enqueueing a no-op that still costs a join.
        free(join);
        *err = 1;
        return zz_unit();
    }
    task.join = join;
    task.frame = NULL;  // Lazily allocated by the trampoline (green only).
    zz_enqueue_task(task);
    zz_value v;
    v.tag = ZZ_TASK_JOIN;
    v.task = join;
    return v;
}

// Spawn fast path for `task.spawn(|...| ...)` closure literals: build the
// worker-owned closure rep directly from the call-site capture arrays and
// enqueue, skipping the intermediate call-site rep (one malloc plus a full
// make/dup layer) that `zz_spawn(zz_closure_make_ex_typed(...))` burns.
// Snapshot isolation is identical (VALUE cells deep-copied, RAW bytes
// copied); only the redundant middle copy disappears.
//
// `is_green` marks suspendable bodies (the lowerer decides eligibility).
// The capture arrays are borrowed for the call (stack `_cap` arrays) —
// every byte the worker needs is copied before return.
zz_value zz_spawn_ex(zz_dispatch_fn fn, void **cells,
                     const unsigned char *kinds, const size_t *sizes,
                     size_t nenv, int is_green, int *err) {
    if (!fn) { *err = 1; return zz_unit(); }
    zz_once(&zz_executor_once, zz_executor_init);
    zz_dup_entry inline_store[ZZ_DUP_INLINE_CAP] = {0};
    zz_dup_memo m = {inline_store, 0, ZZ_DUP_INLINE_CAP, 0};
    zz_value owned =
        zz_closure_dup_build(fn, cells, kinds, sizes, nenv, is_green, err, &m);
    if (m.owned) free(m.items);
    if (owned.tag != ZZ_NATIVE || !owned.payload) {
        *err = 1;
        return zz_unit();
    }
    zz_task_join *join = (zz_task_join *)malloc(sizeof(zz_task_join));
    if (!join) {
        fprintf(stderr, "zz: out of memory (task join)\n");
        exit(1);
    }
    // Static initialization (see `zz_spawn`): assignment, no libc call.
    ZZ_MTX_SET(&join->lock);
    ZZ_CND_SET(&join->cond);
    join->result = zz_unit();
    join->completed = 0;
    join->consumed = 0;
    join->released = 0;
    join->gwait_head = NULL;
    join->gwait_tail = NULL;
    join->gwait_pool = NULL;
    join->gwait_pool_n = 0;
    __atomic_store_n(&join->green_waiters, 0, __ATOMIC_RELAXED);
    __atomic_store_n(&join->gparked, 0, __ATOMIC_RELAXED);
    __atomic_store_n(&join->sleepers, 0, __ATOMIC_RELAXED);
    zz_task_t task;
    task.fn = owned;
    task.join = join;
    task.frame = NULL;
    zz_enqueue_task(task);
    zz_value v;
    v.tag = ZZ_TASK_JOIN;
    v.task = join;
    return v;
}

zz_value zz_task_join_recv_green(zz_value join_val, zz_task_frame *fr, int resume_id, int *err) {
    // No frame (sync call outside any task): degrade to the blocking
    // call — the thread parks, which is always correct.
    if (!fr) {
        zz_value r = zz_task_join_recv(join_val, err);
        zz_suspend_verdict = 0;
        return r;
    }
    if (join_val.tag != ZZ_TASK_JOIN) { *err = 1; return zz_unit(); }
    zz_task_join *join = join_val.task;
    zz_mtx_lock(&join->lock);
    if (join->completed) {
        join->released = 1;
        zz_value result = join->result;
        zz_mtx_unlock(&join->lock);
        *err = 0;
        zz_suspend_verdict = 0;
        return result;
    }
    // Miss: register as green waiter (checkout from the lock-protected
    // pool, FIFO append, counted).
    zz_green_waiter *w = join->gwait_pool;
    if (w) {
        join->gwait_pool = w->next;
        join->gwait_pool_n--;
    } else {
        w = (zz_green_waiter *)malloc(sizeof(zz_green_waiter));
        if (!w) {
            fprintf(stderr, "zz: out of memory (green waiter)\n");
            exit(1);
        }
    }
    w->next = NULL;
    w->frame = fr;
    w->join = NULL;
    w->is_task = 0;
    if (fr->is_task && zz_current_task) {
        w->fn = zz_current_task->fn;
        w->join = zz_current_task->join;
        w->is_task = 1;
    }
    if (join->gwait_tail) {
        join->gwait_tail->next = w;
    } else {
        join->gwait_head = w;
    }
    join->gwait_tail = w;
    __atomic_add_fetch(&join->green_waiters, 1, __ATOMIC_ACQ_REL);
    fr->resume = resume_id;
    if (w->is_task) {
        zz_mtx_unlock(&join->lock);
        *err = 0;
        zz_suspend_verdict = 1;
        return zz_unit();
    }
    // Sync frame: same helping discipline as the channel green path —
    // help first, sleep only while announced on `gparked`.
    for (;;) {
        if (fr->has_value) break;
        zz_mtx_unlock(&join->lock);
        if (zz_worker_help_once()) {
            zz_mtx_lock(&join->lock);
            continue;
        }
        zz_mtx_lock(&join->lock);
        if (fr->has_value) break;
        __atomic_add_fetch(&join->gparked, 1, __ATOMIC_ACQ_REL);
        while (!fr->has_value) {
            zz_cnd_wait(&join->cond, &join->lock);
        }
        __atomic_sub_fetch(&join->gparked, 1, __ATOMIC_ACQ_REL);
        break;
    }
    fr->has_value = 0;
    join->released = 1;
    zz_value result = fr->value;
    zz_mtx_unlock(&join->lock);
    *err = 0;
    zz_suspend_verdict = 0;
    return result;
}

zz_value zz_task_join_recv(zz_value join_val, int *err) {
    if (join_val.tag != ZZ_TASK_JOIN) { *err = 1; return zz_unit(); }
    zz_task_join *join = join_val.task;
    zz_mtx_lock(&join->lock);
    // Same top-up discipline as channel recv: only when genuinely about
    // to park (!completed), at most once; the parked-worker gate + hard
    // cap inside zz_executor_top_up bound the total.
    // Called from any thread (worker or main) — a blocking main thread
    // must also spawn a replacement worker, otherwise a task that only
    // the blocked thread could run strands forever (audit au12).
    if (!join->completed) {
        // Top-up: spawn replacement workers so a task that only the blocked
        // thread could run doesn't strand forever (audit au12).
        zz_executor_top_up();
    }
    // Park on the condvar. A worker will complete the task and signal the
    // condvar via zz_task_join_complete. Announce-then-verify: re-check
    // completed under the lock before waiting, so a completion that happens
    // between the check and the wait is not missed.
    for (;;) {
        if (join->completed) break;
        // Helping (audit CRITICAL-1): same discipline as channel recv —
        // run stranded work instead of parking; the lock is released
        // across the run. Announce-then-verify below is unchanged.
        zz_mtx_unlock(&join->lock);
        if (zz_worker_help_once()) {
            zz_mtx_lock(&join->lock);
            continue;
        }
        zz_mtx_lock(&join->lock);
        if (join->completed) break;
        __atomic_add_fetch(&join->sleepers, 1, __ATOMIC_ACQ_REL);
        while (!join->completed) {
            zz_cnd_wait(&join->cond, &join->lock);
        }
        __atomic_sub_fetch(&join->sleepers, 1, __ATOMIC_ACQ_REL);
        break;
    }
    zz_value result = join->result;
    join->released = 1;
    zz_mtx_unlock(&join->lock);
    // NOTE: AOT `zz_task_join` is a raw malloc'd struct with no refcount,
    // and ZZ values may alias it (multi-recv). Freeing here would UAF any
    // remaining handle copy that later calls task.join. Per Step 8's
    // contingency, the struct is not freed in AOT (leaked at process exit
    // as today); `released` still makes try_join error loudly and marks the
    // handle consumed. VM frees via Arc drop on last handle ref.
    *err = 0;
    return result;
}
zz_value zz_task_try_join(zz_value join_val, int *err) {
    (void)err;
    if (join_val.tag != ZZ_TASK_JOIN) {
        return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
    }
    zz_task_join *join = join_val.task;
    zz_mtx_lock(&join->lock);
    if (!join->completed) {
        zz_mtx_unlock(&join->lock);
        return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
    }
    if (join->released) {
        zz_mtx_unlock(&join->lock);
        // Errors loudly to match VM: `task.try_join` after consume throws.
        // AOT `zz_call_native1` ignores *err, so abort directly instead of
        // silently returning unit (which would diverge from VM).
        fprintf(stderr, "zz: error: task.try_join: handle already consumed (use task.join once)\n");
        exit(1);
    }
    join->consumed = 1;
    zz_value result = zz_clone(join->result);
    zz_mtx_unlock(&join->lock);
    return zz_variant_some(result);
}

// ---- cooperative safepoints ----------------------------------------------
// Called at AOT loop tops. Budget-guarded: one thread-local counter
// decrement per iteration, clock read once per 1024. On quantum expiry
// (1ms of looping without blocking) yields the OS thread so sibling task
// threads get scheduled — the AOT answer to the VM executor's Timeslice
// requeue (C frames cannot suspend, so this is a courtesy yield, not a
// task switch). Steady-state cost ~0.02ns/iter.
#ifndef ZZ_OS_WINDOWS
#include <sched.h>
#endif

static __thread unsigned zz_sp_budget = 1024;
static __thread long long zz_sp_start_ms = 0;

void zz_safepoint(void) {
    if (zz_sp_budget != 0) { zz_sp_budget--; return; }
    zz_sp_budget = 1024;
    long long now_ms = zz_mono_now();
    if (zz_sp_start_ms == 0) { zz_sp_start_ms = now_ms; return; }
    if (now_ms - zz_sp_start_ms >= 1) {
        zz_sp_start_ms = now_ms;
        zz_state_yield_guard();
        zz_yield();
    }
}

// ---- http AOT server -------------------------------------------------------

// Minimal HTTP server for AOT mode: thread-per-connection, fixed "OK" response.
// Route handlers are not supported in AOT (no interpreter to call closures).

#ifndef ZZ_OS_WINDOWS
#include <pthread.h>
#endif
// platform.h is concatenated before this TU and defines ZZ_OS_WINDOWS on
// Windows targets, where Winsock replaces the POSIX socket headers.
// Linux/macOS keep the existing POSIX set (epoll is Linux-only; other
// targets use the poll/select paths below).
#ifdef ZZ_OS_WINDOWS
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <io.h>
#include <direct.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <errno.h>
#include <signal.h>
#else
#include <sys/socket.h>
#include <netinet/in.h>
#include <netinet/tcp.h>
#include <arpa/inet.h>
#include <unistd.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <strings.h>
#include <errno.h>
#include <signal.h>
#ifdef __linux__
#include <sys/epoll.h>
#include <sys/syscall.h>
#include <sys/mman.h>
#include <poll.h>
#include <sched.h>
#endif
#include <fcntl.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <poll.h>
#include <netdb.h>
#ifdef __linux__
#include <malloc.h>
#endif
#endif // ZZ_OS_WINDOWS (socket/include set above)

// One-time network startup (WSAStartup on Windows, no-op on POSIX).
// Called lazily from the TCP natives so binaries pay nothing when the
// net module is unused.
#ifdef ZZ_OS_WINDOWS
static int zz_net_started = 0;
void zz_net_init(void) {
    if (!zz_net_started) {
        WSADATA wsa;
        if (WSAStartup(MAKEWORD(2, 2), &wsa) == 0) zz_net_started = 1;
    }
}
#endif

// Ignore SIGPIPE process-wide (#424): writes to peer-closed sockets
// (client `send`, server `write`) must surface EPIPE as `Result`
// errors, not kill the process with exit 141. Matches Go/Rust runtime
// behavior; the VM side never delivers SIGPIPE either. POSIX-only
// (Windows has no SIGPIPE). Constructor runs before main, so no
// per-send-site auditing is needed — including future socket paths.
#ifndef ZZ_OS_WINDOWS
__attribute__((constructor)) static void zz_init_sigpipe(void) {
    signal(SIGPIPE, SIG_IGN);
}
#endif

struct zz_tcp {
    int fd;
    int closed;
};

// Resolve "host:port" to a sockaddr_in. Returns 0 on success.
static int tcp_resolve(const char *hostport, struct sockaddr_in *out) {
    const char *colon = strrchr(hostport, ':');
    if (!colon) return -1;
    char host[256];
    size_t hl = (size_t)(colon - hostport);
    if (hl >= sizeof host) return -1;
    memcpy(host, hostport, hl);
    host[hl] = '\0';
    int port = atoi(colon + 1);
    if (port <= 0 || port > 65535) return -1;
    if (strcmp(host, "localhost") == 0) {
        strcpy(host, "127.0.0.1");
    }
    memset(out, 0, sizeof *out);
    out->sin_family = AF_INET;
    out->sin_port = htons((uint16_t)port);
    return inet_pton(AF_INET, host, &out->sin_addr) == 1 ? 0 : -1;
}

static zz_tcp *tcp_alloc(int fd) {
    zz_tcp *t = (zz_tcp *)malloc(sizeof(zz_tcp));
    if (!t) {
        fprintf(stderr, "zz: out of memory (tcp)\n");
        exit(1);
    }
    t->fd = fd;
    t->closed = 0;
    return t;
}

// net.tcp_listen(addr) → Result<Ok(listener), Err(msg)>
zz_value zz_tcp_listen(zz_value addr, int *err) {
    (void)err;
    if (addr.tag != ZZ_STR) return zz_variant_err(zz_str_static("tcp_listen: expected a string"));
    struct sockaddr_in sa;
    if (tcp_resolve(zz_str_cptr(addr.s), &sa) != 0) {
        char buf[192];
        int n = snprintf(buf, sizeof buf, "tcp_listen failed: invalid address `%s`", zz_str_cptr(addr.s));
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
    }
    int fd = zz_socket_open(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return zz_variant_err(zz_str_static("tcp_listen failed: socket"));
    int one = 1;
    zz_setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &one, sizeof one);
    if (zz_bind(fd, (struct sockaddr *)&sa, sizeof sa) != 0) {
        char buf[192];
        int n = snprintf(buf, sizeof buf, "tcp_listen failed: %s",
                         zz_socket_strerror(zz_socket_errno()));
        zz_close_socket(fd);
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
    }
    if (zz_listen(fd, 16) != 0) {
        zz_close_socket(fd);
        return zz_variant_err(zz_str_static("tcp_listen failed: listen"));
    }
    return zz_variant_ok((zz_value){ZZ_TCP_LISTENER, {.net = tcp_alloc(fd)}});
}

// net.tcp_connect(addr, timeout_ms) → Result<Ok(stream), Err(msg)>
zz_value zz_tcp_connect(zz_value addr, zz_value timeout_ms, int *err) {
    (void)err;
    if (addr.tag != ZZ_STR) return zz_variant_err(zz_str_static("tcp_connect: expected a string"));
    const char *hostport = zz_str_cptr(addr.s);
    const char *colon = strrchr(hostport, ':');
    if (!colon || colon == hostport || !colon[1]) {
        char buf[192];
        int n = snprintf(buf, sizeof buf, "invalid address: `%s`", hostport);
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
    }
    char host[256];
    size_t hl = (size_t)(colon - hostport);
    if (hl >= sizeof host) {
        char buf[192];
        int n = snprintf(buf, sizeof buf, "invalid address: `%s`", hostport);
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
    }
    memcpy(host, hostport, hl);
    host[hl] = '\0';
    const char *port = colon + 1;
    long toms = timeout_ms.tag == ZZ_INT ? (long)timeout_ms.i : 5000;
    // System resolution (#426): getaddrinfo handles IP literals,
    // "localhost" (hosts file) and DNS names. Every returned address
    // is tried in order so IPv6-first "localhost" still reaches an
    // IPv4 listener and vice versa (#425). First success wins.
    struct addrinfo hints;
    memset(&hints, 0, sizeof hints);
    hints.ai_family = AF_UNSPEC;
    hints.ai_socktype = SOCK_STREAM;
    struct addrinfo *list = NULL;
    int gai = getaddrinfo(host, port, &hints, &list);
    if (gai != 0 || !list) {
        if (list) freeaddrinfo(list);
        char buf[256];
        int n = snprintf(buf, sizeof buf, "invalid address: `%s` (%s)", hostport, gai_strerror(gai));
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
    }
    char last_err[192];
    snprintf(last_err, sizeof last_err, "tcp_connect failed: connection refused");
    int any = 0;
    int fd = -1;
    for (struct addrinfo *ai = list; ai; ai = ai->ai_next) {
        any = 1;
        int cfd = zz_socket_open(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
        if (cfd < 0) {
            snprintf(last_err, sizeof last_err, "tcp_connect failed: %s",
                     zz_socket_strerror(zz_socket_errno()));
            continue;
        }
        // Non-blocking connect so the timeout is honored.
        zz_set_nonblock(cfd);
        int ok = 0;
        int rc = zz_connect(cfd, ai->ai_addr, ai->ai_addrlen);
        if (rc == 0) {
            ok = 1;
        } else if (zz_socket_errno() == ZZ_EINPROGRESS) {
            struct pollfd pfd = { cfd, ZZ_POLLOUT, 0 };
            int pr = zz_poll(&pfd, 1, (int)toms);
            if (pr > 0) {
                int soerr = 0;
                zz_getsockopt_int(cfd, SOL_SOCKET, SO_ERROR, &soerr);
                if (soerr == 0) {
                    ok = 1;
                } else {
                    snprintf(last_err, sizeof last_err, "tcp_connect failed: %s",
                             zz_socket_strerror(soerr));
                }
            } else if (pr == 0) {
                snprintf(last_err, sizeof last_err, "tcp_connect failed: timed out");
            } else {
                snprintf(last_err, sizeof last_err, "tcp_connect failed: %s",
                         zz_socket_strerror(zz_socket_errno()));
            }
        } else {
            snprintf(last_err, sizeof last_err, "tcp_connect failed: %s",
                     zz_socket_strerror(zz_socket_errno()));
        }
        if (ok) {
            fd = cfd;
            zz_set_blocking(fd);
            break;
        }
        zz_close_socket(cfd);
    }
    freeaddrinfo(list);
    if (fd < 0) {
        if (!any) return zz_variant_err(zz_str_static("tcp_connect failed: no addresses found"));
        return zz_variant_err(zz_str_owned(copy_cstr(last_err, strlen(last_err))));
    }
    return zz_variant_ok((zz_value){ZZ_TCP_STREAM, {.net = tcp_alloc(fd)}});
}

// net.tcp_accept(listener) → Result<Ok(stream), Err(msg)>
zz_value zz_tcp_accept(zz_value listener, int *err) {
    (void)err;
    if (listener.tag != ZZ_TCP_LISTENER || !listener.net || listener.net->closed) {
        return zz_variant_err(zz_str_static("tcp_accept failed: not a listener"));
    }
    int cfd = zz_accept(listener.net->fd, NULL, NULL);
    if (cfd < 0) {
        char buf[192];
        int n = snprintf(buf, sizeof buf, "tcp_accept failed: %s",
                         zz_socket_strerror(zz_socket_errno()));
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
    }
    return zz_variant_ok((zz_value){ZZ_TCP_STREAM, {.net = tcp_alloc(cfd)}});
}

// net.tcp_write(stream, data) → Result<Ok(byte_count), Err(msg)>
zz_value zz_tcp_write(zz_value stream, zz_value data, int *err) {
    (void)err;
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("tcp_write failed: not a stream"));
    }
    if (data.tag != ZZ_STR) return zz_variant_err(zz_str_static("tcp_write failed: expected a string"));
    size_t total = 0;
    while (total < data.s->len) {
        ssize_t w = zz_sock_send(stream.net->fd, zz_str_cptr(data.s) + total,
                                 data.s->len - total, 0);
        if (w <= 0) {
            char buf[192];
            int n = snprintf(buf, sizeof buf, "tcp_write failed: %s",
                             zz_socket_strerror(zz_socket_errno()));
            return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
        }
        total += (size_t)w;
    }
    return zz_variant_ok((zz_value){ZZ_INT, {.i = (int64_t)total}});
}

// net.tcp_read(stream, max_bytes) → Result<Ok(str), Err(msg)>
zz_value zz_tcp_read(zz_value stream, zz_value max_bytes, int *err) {
    (void)err;
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("tcp_read failed: not a stream"));
    }
    size_t cap = max_bytes.tag == ZZ_INT && max_bytes.i > 0 ? (size_t)max_bytes.i : 1024;
    char *buf = (char *)malloc(cap);
    ssize_t n = zz_sock_recv(stream.net->fd, buf, cap, 0);
    if (n < 0) {
        free(buf);
        if (zz_socket_errno() == ZZ_EAGAIN || zz_socket_errno() == ZZ_EWOULDBLOCK) {
            return zz_variant_err(zz_str_static("tcp_read failed: timed out"));
        }
        char msg[192];
        int m = snprintf(msg, sizeof msg, "tcp_read failed: %s",
                         zz_socket_strerror(zz_socket_errno()));
        return zz_variant_err(zz_str_owned(copy_cstr(msg, (size_t)m)));
    }
    if (n == 0) {
        free(buf);
        return zz_variant_err(zz_str_static("tcp_read failed: connection closed"));
    }
    return zz_variant_ok(zz_str_owned(copy_cstr(buf, (size_t)n)));
}

// net.tcp_readline(stream) → Result<Ok(line without '\n'), Err(msg)>
zz_value zz_tcp_readline(zz_value stream, int *err) {
    (void)err;
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("tcp_readline failed: not a stream"));
    }
    SB sb = {0};
    char b;
    for (;;) {
        ssize_t n = zz_sock_recv(stream.net->fd, &b, 1, 0);
        if (n <= 0) {
            if (sb.len > 0) break;  // EOF after partial line
            char *msg = sb_take(&sb);
            free(msg);
            if (n < 0) return zz_variant_err(zz_str_static("tcp_readline failed"));
            return zz_variant_err(zz_str_static("connection closed"));
        }
        if (b == '\n') break;
        sb_str(&sb, &b, 1);
    }
    return zz_variant_ok(zz_str_owned(sb_take(&sb)));
}

// net.tcp_read_bytes(stream, max_bytes) → Result<Ok(bytes), Err(msg)>
// Binary-safe read: raw bytes with no UTF-8 decoding (unlike zz_tcp_read,
// which decodes lossy by construction).
zz_value zz_tcp_read_bytes(zz_value stream, zz_value max_bytes, int *err) {
    (void)err;
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("tcp_read_bytes failed: not a stream"));
    }
    size_t cap = max_bytes.tag == ZZ_INT && max_bytes.i > 0 ? (size_t)max_bytes.i : 1024;
    char *buf = (char *)malloc(cap);
    if (!buf) return zz_variant_err(zz_str_static("tcp_read_bytes failed: out of memory"));
    ssize_t n = zz_sock_recv(stream.net->fd, buf, cap, 0);
    if (n < 0) {
        free(buf);
        if (zz_socket_errno() == ZZ_EAGAIN || zz_socket_errno() == ZZ_EWOULDBLOCK) {
            return zz_variant_err(zz_str_static("tcp_read_bytes failed: timed out"));
        }
        char msg[192];
        int m = snprintf(msg, sizeof msg, "tcp_read_bytes failed: %s",
                         zz_socket_strerror(zz_socket_errno()));
        return zz_variant_err(zz_str_owned(copy_cstr(msg, (size_t)m)));
    }
    if (n == 0) {
        free(buf);
        return zz_variant_err(zz_str_static("tcp_read_bytes failed: connection closed"));
    }
    zz_value out = zz_bytes_new((const unsigned char *)buf, (size_t)n);
    free(buf);
    if (out.tag != ZZ_BYTES) {
        return zz_variant_err(zz_str_static("tcp_read_bytes failed: out of memory"));
    }
    return zz_variant_ok(out);
}

// net.tcp_write_bytes(stream, bytes) → Result<Ok(int), Err(msg)>
zz_value zz_tcp_write_bytes(zz_value stream, zz_value data, int *err) {
    (void)err;
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("tcp_write_bytes failed: not a stream"));
    }
    if (data.tag != ZZ_BYTES || !data.bytes) {
        return zz_variant_err(zz_str_static("tcp_write_bytes failed: expected bytes"));
    }
    const unsigned char *p = data.bytes->buf->data + data.bytes->off;
    size_t len = data.bytes->len;
    size_t total = 0;
    while (total < len) {
        ssize_t w = zz_sock_send(stream.net->fd, p + total, len - total, 0);
        if (w <= 0) {
            char buf[192];
            int n = snprintf(buf, sizeof buf, "tcp_write_bytes failed: %s",
                             zz_socket_strerror(zz_socket_errno()));
            return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
        }
        total += (size_t)w;
    }
    return zz_variant_ok((zz_value){ZZ_INT, {.i = (int64_t)total}});
}

// net.tcp_read_exact(stream, n) → Result<Ok(bytes len n), Err(msg)>
// Loops until exactly `n` bytes arrive (MSG_WAITALL would also work but
// hides short-read vs close distinctions; the loop keeps errno mapping
// identical to the VM side).
zz_value zz_tcp_read_exact(zz_value stream, zz_value n, int *err) {
    (void)err;
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("tcp_read_exact failed: not a stream"));
    }
    if (n.tag != ZZ_INT || n.i <= 0 || n.i > 64 * 1024 * 1024) {
        return zz_variant_err(zz_str_static("tcp_read_exact failed: bad length (want 1..67108864)"));
    }
    size_t want = (size_t)n.i;
    unsigned char *buf = (unsigned char *)malloc(want);
    if (!buf) return zz_variant_err(zz_str_static("tcp_read_exact failed: out of memory"));
    size_t got = 0;
    while (got < want) {
        ssize_t r = zz_sock_recv(stream.net->fd, buf + got, want - got, 0);
        if (r < 0) {
            free(buf);
            if (zz_socket_errno() == ZZ_EAGAIN || zz_socket_errno() == ZZ_EWOULDBLOCK) {
                return zz_variant_err(zz_str_static("tcp_read_exact failed: timed out"));
            }
            char msg[192];
            int m = snprintf(msg, sizeof msg, "tcp_read_exact failed: %s",
                             zz_socket_strerror(zz_socket_errno()));
            return zz_variant_err(zz_str_owned(copy_cstr(msg, (size_t)m)));
        }
        if (r == 0) {
            free(buf);
            return zz_variant_err(zz_str_static("tcp_read_exact failed: connection closed"));
        }
        got += (size_t)r;
    }
    zz_value out = zz_bytes_new(buf, want);
    free(buf);
    if (out.tag != ZZ_BYTES) {
        return zz_variant_err(zz_str_static("tcp_read_exact failed: out of memory"));
    }
    return zz_variant_ok(out);
}

// net.tcp_shutdown(stream) → Result<Ok(unit), Err(msg)>
// Real shutdown: both directions stop. The fd stays valid for
// address queries; later I/O fails naturally at the syscall layer.
zz_value zz_tcp_shutdown(zz_value stream, int *err) {
    (void)err;
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("tcp_shutdown failed: not a stream"));
    }
#ifdef ZZ_OS_WINDOWS
    int how = SD_BOTH;
#else
    int how = SHUT_RDWR;
#endif
    if (zz_shutdown(stream.net->fd, how) != 0 && zz_socket_errno() != ZZ_ENOTCONN) {
        char msg[192];
        int m = snprintf(msg, sizeof msg, "tcp_shutdown failed: %s",
                         zz_socket_strerror(zz_socket_errno()));
        return zz_variant_err(zz_str_owned(copy_cstr(msg, (size_t)m)));
    }
    return zz_variant_ok(zz_unit());
}

// ---- std.cell shared-mutable slots --------------------------------------
typedef struct {
    uint64_t id;
    int live;
    zz_value val;
} zz_cell_slot;

static zz_cell_slot *zz_cells = NULL;
static size_t zz_cell_n = 0;
static size_t zz_cell_cap = 0;
static uint64_t zz_cell_next = 1;
static zz_mtx_t zz_cell_mu = ZZ_MTX_INIT;

static zz_cell_slot *zz_cell_find(uint64_t id) {
    for (size_t i = 0; i < zz_cell_n; i++) {
        if (zz_cells[i].live && zz_cells[i].id == id) return &zz_cells[i];
    }
    return NULL;
}

// cell.new(v) → cell id (plain int; AOT Opaque("cell") lowers to ids,
// mirroring the int-id convention of the staticlib FFI handles).
//
// Retaining-store contract (matches `zz_assign`, `zz_array_push`,
// `zz_dict_set`, `zz_object_set_field`): the argument may alias the
// per-iteration loop arena (e.g. `tmp := [..]; cell.new(tmp)` — the Decl
// site is NonEscaping/arena while the call marks only the Ident use as
// escaping). A bare `zz_clone` would store that alias: arena strings
// (refs==0), LIT/ARENA_MAGIC arrays and arena dicts are never retained,
// so the next `zz_arena_reset` reuses the memory and the pool dangles
// (garbage reads; garbage `len` → wild `free(): invalid pointer` on
// release — issue #410). `zz_clone_for_store` is the share convention:
// heap values arrive with exactly one extra share for the pool, arena
// values arrive as fresh heap copies.
//
// Ids are process-unique and never reused within a process (mirroring
// the VM's monotonic `NEXT_ID`): slot storage is recycled, but every
// allocation mints a fresh id. Reusing a dead slot's old id would alias
// a stale copied handle (e.g. a `TT` struct passed by value through
// search recursion) onto an unrelated new cell.
static uint64_t zz_cell_fresh_id(void) {
    uint64_t id = zz_cell_next++;
    if (id == 0) id = zz_cell_next++;
    // 0 is the invalid sentinel and ZZ_INT ids must be positive: the
    // pool contract rejects `id.i <= 0`, so never mint those. Exhaustion
    // (2^63 ids) is practically impossible; abort loudly like `alloc`
    // instead of aliasing two live cells.
    if (id == 0 || (int64_t)id <= 0) {
        fprintf(stderr, "zz: cell id space exhausted\n");
        abort();
    }
    return id;
}
zz_value zz_cell_new(zz_value v, int *err) {
    (void)err;
    // Heal before taking the lock: the copy may malloc (no pool state
    // touched), keeping the critical section to the slot insert.
    // Share convention (`zz_clone_for_store`): the caller keeps its own
    // share; the pool takes exactly one of its own (heap bump, or a fresh
    // heap copy for arena-owned values — see issue #410).
    zz_value stored = zz_clone_for_store(v);
    zz_mtx_lock(&zz_cell_mu);
    if (zz_cell_n == zz_cell_cap) {
        size_t nc = zz_cell_cap == 0 ? 16 : zz_cell_cap * 2;
        zz_cell_slot *ns = (zz_cell_slot *)realloc(zz_cells, nc * sizeof(zz_cell_slot));
        if (!ns) {
            zz_mtx_unlock(&zz_cell_mu);
            zz_release(&stored);
            return zz_variant_err(zz_str_static("cell.new: out of memory"));
        }
        zz_cells = ns;
        zz_cell_cap = nc;
    }
    for (size_t i = 0; i < zz_cell_n; i++) {
        if (!zz_cells[i].live) {
            zz_cells[i].live = 1;
            zz_cells[i].val = stored;
            uint64_t id = zz_cell_fresh_id();
            zz_cells[i].id = id;
            zz_mtx_unlock(&zz_cell_mu);
            return (zz_value){ZZ_INT, {.i = (int64_t)id}};
        }
    }
    uint64_t id = zz_cell_fresh_id();
    zz_cells[zz_cell_n].id = id;
    zz_cells[zz_cell_n].live = 1;
    zz_cells[zz_cell_n].val = stored;
    zz_cell_n++;
    zz_mtx_unlock(&zz_cell_mu);
    return (zz_value){ZZ_INT, {.i = (int64_t)id}};
}

// cell.get(id) → Result<ok(value clone), err> (.err when dropped/unknown).
zz_value zz_cell_get(zz_value id, int *err) {
    (void)err;
    if (id.tag != ZZ_INT || id.i <= 0) {
        return zz_variant_err(zz_str_static("cell.get: not a cell"));
    }
    zz_mtx_lock(&zz_cell_mu);
    zz_cell_slot *s = zz_cell_find((uint64_t)id.i);
    if (!s) {
        zz_mtx_unlock(&zz_cell_mu);
        return zz_variant_err(zz_str_static("cell.get: cell was dropped"));
    }
    zz_value out = zz_clone(s->val);
    zz_mtx_unlock(&zz_cell_mu);
    return zz_variant_ok(out);
}

// cell.set(id, v) → Result<ok(true), err>.
zz_value zz_cell_set(zz_value id, zz_value v, int *err) {
    (void)err;
    if (id.tag != ZZ_INT || id.i <= 0) {
        return zz_variant_err(zz_str_static("cell.set: not a cell"));
    }
    // Same retaining-store contract as `zz_cell_new`: heal the incoming
    // value to heap ownership before publishing it into the pool, so a
    // loop-arena alias can never dangle past the iteration reset.
    zz_value stored = zz_clone_for_store(v);
    zz_mtx_lock(&zz_cell_mu);
    zz_cell_slot *s = zz_cell_find((uint64_t)id.i);
    if (!s) {
        zz_mtx_unlock(&zz_cell_mu);
        zz_release(&stored);
        return zz_variant_err(zz_str_static("cell.set: cell was dropped"));
    }
    zz_release(&s->val);
    s->val = stored;
    zz_mtx_unlock(&zz_cell_mu);
    return zz_variant_ok((zz_value){ZZ_BOOL, {.b = true}});
}

// cell.drop(id) → plain bool (idempotent). NOTE: the checker signature
// is plain Bool, NOT Result — so this returns the bare value, unlike
// get/set (Result). Wrapping it in zz_variant_ok here was a real bug:
// the call site reads `.b` directly and saw the wrapper payload instead.
zz_value zz_cell_drop(zz_value id, int *err) {
    (void)err;
    if (id.tag != ZZ_INT || id.i <= 0) {
        return (zz_value){ZZ_BOOL, {.b = false}};
    }
    zz_mtx_lock(&zz_cell_mu);
    zz_cell_slot *s = zz_cell_find((uint64_t)id.i);
    if (!s) {
        zz_mtx_unlock(&zz_cell_mu);
        return (zz_value){ZZ_BOOL, {.b = false}};
    }
    zz_release(&s->val);
    s->val = zz_unit();
    s->live = 0;
    zz_mtx_unlock(&zz_cell_mu);
    return (zz_value){ZZ_BOOL, {.b = true}};
}

static zz_value tcp_addr(zz_value stream, int peer, int *err) {
    (void)err;
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("addr_failed"));
    }
    struct sockaddr_in sa;
    zz_socklen_t slen = sizeof sa;
    if (peer ? getpeername(stream.net->fd, (struct sockaddr *)&sa, &slen) != 0
             : getsockname(stream.net->fd, (struct sockaddr *)&sa, &slen) != 0) {
        char msg[192];
        int m = snprintf(msg, sizeof msg, "%s failed: %s", peer ? "peer_addr" : "local_addr",
                         zz_socket_strerror(zz_socket_errno()));
        return zz_variant_err(zz_str_owned(copy_cstr(msg, (size_t)m)));
    }
    char ip[INET_ADDRSTRLEN];
    inet_ntop(AF_INET, &sa.sin_addr, ip, sizeof ip);
    char buf[64];
    int n = snprintf(buf, sizeof buf, "%s:%d", ip, ntohs(sa.sin_port));
    return zz_variant_ok(zz_str_owned(copy_cstr(buf, (size_t)n)));
}

zz_value zz_tcp_peer_addr(zz_value stream, int *err) { return tcp_addr(stream, 1, err); }
zz_value zz_tcp_local_addr(zz_value stream, int *err) { return tcp_addr(stream, 0, err); }

// net.set_read_timeout / set_write_timeout → Result<Ok(true), Err(msg)>
zz_value zz_tcp_set_read_timeout(zz_value stream, zz_value ms, int *err) {
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("set_read_timeout failed"));
    }
#ifdef ZZ_OS_WINDOWS
    DWORD tv = (DWORD)(ms.tag == ZZ_INT ? ms.i : 0);
    if (setsockopt(stream.net->fd, SOL_SOCKET, SO_RCVTIMEO, (const char *)&tv,
                   sizeof tv) != 0) {
        return zz_variant_err(zz_str_static("set_read_timeout failed"));
    }
#else
    struct timeval tv;
    tv.tv_sec = (ms.tag == ZZ_INT ? ms.i : 0) / 1000;
    tv.tv_usec = (ms.tag == ZZ_INT ? ms.i : 0) % 1000 * 1000;
    if (setsockopt(stream.net->fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof tv) != 0) {
        return zz_variant_err(zz_str_static("set_read_timeout failed"));
    }
#endif
    return zz_variant_ok((zz_value){ZZ_BOOL, {.b = true}});
}

zz_value zz_tcp_set_write_timeout(zz_value stream, zz_value ms, int *err) {
    if (stream.tag != ZZ_TCP_STREAM || !stream.net || stream.net->closed) {
        return zz_variant_err(zz_str_static("set_write_timeout failed"));
    }
#ifdef ZZ_OS_WINDOWS
    DWORD tv = (DWORD)(ms.tag == ZZ_INT ? ms.i : 0);
    if (setsockopt(stream.net->fd, SOL_SOCKET, SO_SNDTIMEO, (const char *)&tv,
                   sizeof tv) != 0) {
        return zz_variant_err(zz_str_static("set_write_timeout failed"));
    }
#else
    struct timeval tv;
    tv.tv_sec = (ms.tag == ZZ_INT ? ms.i : 0) / 1000;
    tv.tv_usec = (ms.tag == ZZ_INT ? ms.i : 0) % 1000 * 1000;
    if (setsockopt(stream.net->fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof tv) != 0) {
        return zz_variant_err(zz_str_static("set_write_timeout failed"));
    }
#endif
    return zz_variant_ok((zz_value){ZZ_BOOL, {.b = true}});
}

// =====================================================================
//  SQLite — prepared-statement FFI (zero-alloc binding path)
// =====================================================================
//
//  Contract (mirrors the rusqlite natives in zz_stdlib):
//    - `zz_db_open(path)` → ZZ_DB handle (sqlite3* boxed, :memory: ok).
//    - `zz_db_exec(db, sql, binds, n)` → int rows-changed. Uses
//      sqlite3_prepare_v2 + sqlite3_bind_* + sqlite3_step; the SQL
//      template is a static C string with ?N placeholders, bound values
//      arrive as zz_values — never string-concatenated.
//    - `zz_db_query(db, sql, binds, n)` → array of row dicts
//      (positional c0..cN keys; struct mapping happens at the ZZ
//      layer via field order).
//    - `zz_db_close(db)` → unit (or closed when the last reference drops).
#if ZZ_HAS_SQLITE3
#include <sqlite3.h>
// Non-DB programs still carry the inline ARC DB hook, which resolves to
// `zz_db_backend_close`; keep its only SQLite reference weak so binaries
// that never open a SQLite handle do not need to link libsqlite3. A
// SQLite handle can only exist when the compiler linked the library.
#if defined(__GNUC__) || defined(__clang__)
#pragma weak sqlite3_close
#endif
#endif

// ---- SQL backends (sqlite embedded, postgres via staticlib) ----
//
// `ZZ_DB` values point at a heap handle recording the backend, so
// `sqlz.*`/`pg.*` query/exec/close dispatch at runtime (the URL scheme
// is only sniffed once, at open). Postgres symbols come from
// `libzz_native_rt.a`, which the build links whenever any sqlz/pg
// native is reachable (see `needs_native_rt`).
typedef enum { ZZDB_CLOSED = -1, ZZDB_SQLITE = 0, ZZDB_PG = 1 } zz_db_backend;
typedef struct {
    size_t refs;        // atomic: last release closes the backend
    int backend;
    union {
        void *sqlite;   // sqlite3* (ZZDB_SQLITE)
        uint64_t pg_id; // staticlib pool id (ZZDB_PG)
    };
} zz_db_handle;

// Postgres backend (Rust staticlib). The archive is compiled per link
// profile: `-DZZ_LINK_PG=1` when the program can actually reach PG (the
// build links and force-extracts `libzz_native_rt.a`), `0` otherwise.
// Programs that never touch PG must not carry even a *weak* reference:
// Darwin's ld64 rejects an unresolved `weak_import` in an executable
// (ELF allows it), which broke every non-PG AOT link on macOS.
// `ZZ_LINK_PG` is defined by `cache::build_compile_flags`; the default
// keeps the historical weak-reference shape for direct C builds.
#ifndef ZZ_LINK_PG
#define ZZ_LINK_PG 1
#endif

#if ZZ_LINK_PG
#if defined(__APPLE__)
#define ZZ_WEAK_IMPORT __attribute__((weak_import))
#else
#define ZZ_WEAK_IMPORT __attribute__((weak))
#endif
uint64_t zz_pg_connect_raw(const char *info, size_t len) ZZ_WEAK_IMPORT;
int64_t zz_pg_exec_raw(uint64_t id, const char *sql, size_t len, const zz_value *binds, size_t nbinds) ZZ_WEAK_IMPORT;
zz_value zz_pg_query_raw(uint64_t id, const char *sql, size_t len, const zz_value *binds, size_t nbinds) ZZ_WEAK_IMPORT;
void zz_pg_close_raw(uint64_t id) ZZ_WEAK_IMPORT;
#endif

// Close the backend once and leave the shell as a tombstone. Idempotent:
// a closed handle stays closed, and stale ZZ values read empty results.
static void zz_db_backend_close(zz_db_handle *h) {
    if (!h) return;
    if (h->backend == ZZDB_PG) {
#if ZZ_LINK_PG
        zz_pg_close_raw(h->pg_id);
#endif
        // Without the backend no PG handle can exist (the creation sites
        // below refuse), so there is nothing to close.
    }
#if ZZ_HAS_SQLITE3
    else if (h->backend == ZZDB_SQLITE) {
        sqlite3_close((sqlite3 *)h->sqlite);
    }
#endif
    h->backend = ZZDB_CLOSED;
    h->sqlite = NULL;
}

void zz_db_retain_handle(void *db) {
    if (!db) return;
    __atomic_add_fetch(&((zz_db_handle *)db)->refs, 1, __ATOMIC_RELAXED);
}

// Last ZZ reference: close the connection and free the shell, matching
// the VM's Arc-drop lifetime. Explicit sqlz.close still tombstones the
// handle early; this only reclaims it after every alias is gone.
void zz_db_release_handle(void *db) {
    if (!db) return;
    zz_db_handle *h = (zz_db_handle *)db;
    if (__atomic_sub_fetch(&h->refs, 1, __ATOMIC_ACQ_REL) != 0) return;
    zz_db_backend_close(h);
    free(h);
}

// `pg.connect(conninfo)` — URL or keyword form (the driver parses both).
// Connection failures trap (VM parity: `pg.connect failed`), never a
// NULL handle: a refused/unreachable server must fail loudly. The
// conninfo is never printed (it may carry passwords).
zz_value zz_pg_connect(zz_value info, int *err) {
    (void)err;
#if !ZZ_LINK_PG
    (void)info;
    fprintf(stderr, "zz error: pg.connect failed: postgres support not linked in\n");
    exit(1);
#else
    if (info.tag != ZZ_STR || !info.s) {
        fprintf(stderr, "zz error: pg.connect failed: expected a connection string\n");
        exit(1);
    }
    if (!zz_pg_connect_raw) {
        fprintf(stderr, "zz error: pg.connect failed: postgres support not linked in\n");
        exit(1);
    }
    uint64_t id = zz_pg_connect_raw(zz_str_cptr(info.s), info.s->len);
    if (id == 0) {
        fprintf(stderr, "zz error: pg.connect failed: connection refused or unreachable\n");
        exit(1);
    }
    zz_db_handle *h = (zz_db_handle *)malloc(sizeof(zz_db_handle));
    if (!h) {
        zz_pg_close_raw(id);
        fprintf(stderr, "zz: out of memory (pg handle)\n");
        exit(1);
    }
    h->refs = 1;
    h->backend = ZZDB_PG;
    h->pg_id = id;
    return (zz_value){ZZ_DB, {.db = h}};
#endif
}

zz_value zz_db_open(zz_value path, int *err) {
    (void)err;
    if (path.tag != ZZ_STR || !path.s) return (zz_value){ZZ_DB, {.db = NULL}};
    const char *p = zz_str_cptr(path.s);
    // Postgres URLs route to the Rust wire driver (staticlib); the
    // handle enum below records the backend so query/exec/close
    // dispatch without re-sniffing.
    if (strncmp(p, "postgres://", 11) == 0 || strncmp(p, "postgresql://", 13) == 0) {
#if !ZZ_LINK_PG
        fprintf(stderr, "zz error: pg.connect failed: postgres support not linked in\n");
        exit(1);
#else
        if (!zz_pg_connect_raw) {
            fprintf(stderr, "zz error: pg.connect failed: postgres support not linked in\n");
            exit(1);
        }
        uint64_t id = zz_pg_connect_raw(p, path.s->len);
        if (id == 0) {
            fprintf(stderr, "zz error: pg.connect failed: connection refused or unreachable\n");
            exit(1);
        }
        zz_db_handle *h = (zz_db_handle *)malloc(sizeof(zz_db_handle));
        if (!h) {
            fprintf(stderr, "zz: out of memory (pg handle)\n");
            exit(1);
        }
        h->refs = 1;
        h->backend = ZZDB_PG;
        h->pg_id = id;
        return (zz_value){ZZ_DB, {.db = h}};
#endif
    }
#if ZZ_HAS_SQLITE3
    sqlite3 *conn = NULL;
    int rc;
    if (strcmp(p, ":memory:") == 0) rc = sqlite3_open(":memory:", &conn);
    else {
        /* Strip optional `sqlite://` prefix (scheme routing). */
        const char *sp = (strncmp(p, "sqlite://", 9) == 0) ? p + 9 : p;
        if (sp[0] == '\0') rc = sqlite3_open(":memory:", &conn);
        else rc = sqlite3_open(sp, &conn);
    }
    if (rc != SQLITE_OK) {
        if (conn) sqlite3_close(conn);
        return (zz_value){ZZ_DB, {.db = NULL}};
    }
    zz_db_handle *h = (zz_db_handle *)malloc(sizeof(zz_db_handle));
    if (!h) {
        sqlite3_close(conn);
        return (zz_value){ZZ_DB, {.db = NULL}};
    }
    h->refs = 1;
    h->backend = ZZDB_SQLITE;
    h->sqlite = conn;
    return (zz_value){ZZ_DB, {.db = h}};
#else
    (void)p;
    return (zz_value){ZZ_DB, {.db = NULL}};
#endif
}

static int zz_db_bind_all(
#if ZZ_HAS_SQLITE3
    sqlite3_stmt *st,
#endif
    zz_value *binds, size_t nbinds, int *err) {
    (void)err;
    for (size_t i = 0; i < nbinds; i++) {
        zz_value v = binds[i];
#if ZZ_HAS_SQLITE3
        int idx = (int)i + 1;
        int rc = SQLITE_OK;
        switch (v.tag) {
        case ZZ_INT: rc = sqlite3_bind_int64(st, idx, v.i); break;
        case ZZ_FLOAT: rc = sqlite3_bind_double(st, idx, v.f); break;
        case ZZ_BOOL: rc = sqlite3_bind_int(st, idx, v.b ? 1 : 0); break;
        case ZZ_STR:
            rc = v.s ? sqlite3_bind_text(st, idx, zz_str_cptr(v.s), (int)v.s->len, SQLITE_TRANSIENT) : sqlite3_bind_null(st, idx);
            break;
        case ZZ_OPTION_NONE: rc = sqlite3_bind_null(st, idx); break;
        case ZZ_OPTION_SOME:
            if (v.payload) {
                zz_value inner = *v.payload;
                if (inner.tag == ZZ_INT) rc = sqlite3_bind_int64(st, idx, inner.i);
                else if (inner.tag == ZZ_FLOAT) rc = sqlite3_bind_double(st, idx, inner.f);
                else if (inner.tag == ZZ_BOOL) rc = sqlite3_bind_int(st, idx, inner.b ? 1 : 0);
                else if (inner.tag == ZZ_STR && inner.s) rc = sqlite3_bind_text(st, idx, zz_str_cptr(inner.s), (int)inner.s->len, SQLITE_TRANSIENT);
                else rc = sqlite3_bind_null(st, idx);
            } else rc = sqlite3_bind_null(st, idx);
            break;
        default: rc = sqlite3_bind_null(st, idx); break;
        }
        if (rc != SQLITE_OK) return rc;
#else
        (void)v;
#endif
    }
    return 0;
}

// ---- transaction error flag --------------------------------------------
static int _zz_tx_error = 0;
void zz_tx_set_error(void)   { _zz_tx_error = 1; }
void zz_tx_reset_error(void) { _zz_tx_error = 0; }
int  zz_tx_has_error(void)   { return _zz_tx_error; }

zz_value zz_db_exec_raw(zz_value db, const char *sql, zz_value *binds, size_t nbinds, int *err) {
    (void)err;
    if (db.tag != ZZ_DB || !db.db || !sql) return zz_int(0);
    zz_db_handle *h = (zz_db_handle *)db.db;
    // Closed tombstones (and NULL handles above) degrade to empty
    // results — never touch a freed backend through a stale value.
    if (h->backend != ZZDB_SQLITE && h->backend != ZZDB_PG) {
        return zz_int(0);
    }
    if (h->backend == ZZDB_PG) {
#if ZZ_LINK_PG
        int64_t n = zz_pg_exec_raw(h->pg_id, sql, strlen(sql), binds, nbinds);
        // The Rust side reports failure as -1 (a bare 0 is a legitimate
        // "no rows changed"); flag it exactly like the SQLite path so
        // inlined transactions roll back.
        if (n < 0) {
            zz_tx_set_error();
            n = 0;
        }
        return zz_int(n);
#else
        return zz_int(0); // unreachable: no PG handle without the backend
#endif
    }
#if ZZ_HAS_SQLITE3
    sqlite3 *conn = (sqlite3 *)h->sqlite;
    sqlite3_stmt *st = NULL;
    if (sqlite3_prepare_v2(conn, sql, -1, &st, NULL) != SQLITE_OK) return zz_int(0);
    if (zz_db_bind_all(st, binds, nbinds, err) != SQLITE_OK) { sqlite3_finalize(st); return zz_int(0); }
    int rc = sqlite3_step(st);
    int changed = sqlite3_changes(conn);
    sqlite3_finalize(st);
    if (rc != SQLITE_DONE && rc != SQLITE_ROW) { zz_tx_set_error(); return zz_int(0); }
    return zz_int((int64_t)changed);
#else
    (void)binds; (void)nbinds;
    return zz_int(0);
#endif
}

zz_value zz_db_query_raw(zz_value db, const char *sql, zz_value *binds, size_t nbinds, int *err) {
    (void)err;
    zz_value out = zz_array_new();
    if (db.tag != ZZ_DB || !db.db || !sql) return out;
    zz_db_handle *h = (zz_db_handle *)db.db;
    // Closed tombstones (and NULL handles above) degrade to empty
    // results — never touch a freed backend through a stale value.
    if (h->backend != ZZDB_SQLITE && h->backend != ZZDB_PG) {
        return out;
    }
    if (h->backend == ZZDB_PG) {
#if ZZ_LINK_PG
        zz_release(&out);
        return zz_pg_query_raw(h->pg_id, sql, strlen(sql), binds, nbinds);
#else
        return out; // unreachable: no PG handle without the backend
#endif
    }
#if ZZ_HAS_SQLITE3
    sqlite3 *conn = (sqlite3 *)h->sqlite;
    sqlite3_stmt *st = NULL;
    if (sqlite3_prepare_v2(conn, sql, -1, &st, NULL) != SQLITE_OK) return out;
    if (zz_db_bind_all(st, binds, nbinds, err) != SQLITE_OK) { sqlite3_finalize(st); return out; }
    int ncol = sqlite3_column_count(st);
    int rc;
    while ((rc = sqlite3_step(st)) == SQLITE_ROW) {
        zz_value row = zz_dict_new();
        for (int i = 0; i < ncol; i++) {
            /* Real SQL column name so ZZ struct field access
               (e.g. users[0].id) works in AOT mode, PLUS the
               positional "cN" alias so unannotated `row{c0..}`
               reads (the VM fallback shape) work too. Both keys
               point at the same value; a column literally named
               e.g. "c0" simply overwrites with an identical value. */
            const char *cname = sqlite3_column_name(st, i);
            char fallback[32];
            if (!cname || !cname[0]) {
                snprintf(fallback, sizeof fallback, "c%d", i);
                cname = fallback;
            }
            zz_value val;
            switch (sqlite3_column_type(st, i)) {
            case SQLITE_INTEGER: {
                long long iv = sqlite3_column_int64(st, i);
                /* Declared booleans (`BIT`/`BOOL`/`BOOLEAN`) read as
                   ZZ booleans — SQLite has no boolean storage class,
                   so 0 is false and anything else is true. Mirrors the
                   rusqlite mapping (see `sqlite_bool_decl`). */
                const char *dt = sqlite3_column_decltype(st, i);
                if (dt && (zz_strcasecmp(dt, "BIT") == 0 || zz_strcasecmp(dt, "BOOL") == 0
                           || zz_strcasecmp(dt, "BOOLEAN") == 0)) {
                    val = zz_bool(iv != 0);
                } else {
                    val = zz_int(iv);
                }
                break;
            }
            case SQLITE_FLOAT: val = zz_float(sqlite3_column_double(st, i)); break;
            case SQLITE_TEXT: {
                const unsigned char *t = sqlite3_column_text(st, i);
                int n = sqlite3_column_bytes(st, i);
                val = zz_str_owned(copy_cstr((const char *)t, (size_t)(n < 0 ? 0 : n)));
                break;
            }
            case SQLITE_NULL: val = (zz_value){ZZ_OPTION_NONE, {.payload = NULL}}; break;
            default: {
                const unsigned char *t = sqlite3_column_text(st, i);
                int n = sqlite3_column_bytes(st, i);
                if (t) val = zz_str_owned(copy_cstr((const char *)t, (size_t)(n < 0 ? 0 : n)));
                else val = (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
                break;
            }
            }
            int derr = 0;
            zz_value k = zz_str_owned(copy_cstr(cname, strlen(cname)));
            /* Clone for the positional alias below: `zz_index_set`
               adopts the value (move convention), so the second
               insert needs its own reference. */
            zz_value alias_val = zz_clone(val);
            zz_index_set(&row, k, val, &derr);
            char poskey[32];
            snprintf(poskey, sizeof poskey, "c%d", i);
            if (strcmp(poskey, cname) != 0) {
                zz_value ka = zz_str_owned(copy_cstr(poskey, strlen(poskey)));
                int aerr2 = 0;
                zz_index_set(&row, ka, alias_val, &aerr2);
                (void)aerr2;
            } else {
                zz_release(&alias_val);
            }
            (void)derr;
        }
        int aerr = 0;
        // Move-aware push: `out` is ours and stays live as the result, so
        // grow it in place instead of duplicating every row.
        out = zz_vec_push_take(out, row, &aerr);
        (void)aerr;
    }
    sqlite3_finalize(st);
#else
    (void)binds; (void)nbinds;
#endif
    return out;
}

zz_value zz_db_close(zz_value db, int *err) {
    (void)err;
    if (db.tag == ZZ_DB && db.db) {
        // Tombstone, don't free: the ZZ value still points here and a
        // use-after-close must degrade to empty results (like the VM's
        // error), never a dangling read. The shell is freed when the
        // last ZZ reference is released (zz_db_release_handle).
        zz_db_backend_close((zz_db_handle *)db.db);
    }
    return zz_unit();
}

// Native-convention wrappers: (db, sql_str, binds_array, err).
// Unpack the binds array into a C slice, then delegate to the raw FFI.
zz_value zz_db_exec(zz_value db, zz_value sql, zz_value binds, int *err) {
    const char *tmpl = (sql.tag == ZZ_STR && sql.s) ? zz_str_cptr(sql.s) : "";
    zz_value *items = NULL;
    size_t n = 0;
    if (binds.tag == ZZ_ARRAY && binds.arr) {
        items = binds.arr->items;
        n = binds.arr->len;
    }
    return zz_db_exec_raw(db, tmpl, items, n, err);
}

zz_value zz_db_query(zz_value db, zz_value sql, zz_value binds, int *err) {
    const char *tmpl = (sql.tag == ZZ_STR && sql.s) ? zz_str_cptr(sql.s) : "";
    zz_value *items = NULL;
    size_t n = 0;
    if (binds.tag == ZZ_ARRAY && binds.arr) {
        items = binds.arr->items;
        n = binds.arr->len;
    }
    return zz_db_query_raw(db, tmpl, items, n, err);
}

// =====================================================================
//  Epoll HTTP Server — Threaded Single-Process Event Loop
// =====================================================================
//
//  Architecture (ultra-lean: the whole server must stay under ~3 MB RSS):
//    - ONE process, N pthreads (N = online CPUs) sharing everything:
//      route table, mappings and heap exist once, not once per worker.
//    - Each thread runs its own epoll_create1() + epoll_wait() loop over
//      the SHARED non-blocking listen fd (edge-triggered; every thread
//      drains accepts until EAGAIN — duplicate wakeups are harmless).
//    - Per-thread fixed Connection pool (no malloc per connection).
//      Static buffers are deliberately small (1 KB head + 2 KB reply):
//      real heads/replies are ~100 B; anything bigger overflows to the
//      existing heap paths (head_dyn / wbuf), so only the common case
//      stays malloc-free while big requests still work.
//    - Pool overflow sheds load by closing the new fd (no queueing).
//
//  Connection state machine:
//    CONN_READING → CONN_READING_BODY → dispatch → CONN_WRITING
//      → CONN_KEEP_ALIVE (HTTP/1.1 or explicit keep-alive) or CONN_CLOSED.
//    Error replies (400/413/431/500) always close: framing past a failed
//    request cannot be trusted.

// 32 slots x (256 B head + 512 B reply) = 24 KB per thread untouched.
// 128 total slots still covers c100; bigger heads/replies overflow to
// the heap paths (head_dyn / wbuf), so small statics only accelerate
// the common case: wrk heads are ~150 B, our replies ~100 B.
#define HTTP_WORKER_SLOTS 32
#define READ_BUF_SIZE   256
#define WRITE_BUF_SIZE  512
#define MAX_EVENTS      128

typedef enum {
    CONN_CONNECTED  = 0,
    CONN_READING    = 1,
    CONN_PARSED     = 2,
    CONN_WRITING    = 3,
    CONN_KEEP_ALIVE = 4,
    CONN_CLOSED     = 5,
    CONN_READING_BODY = 6,
} ConnState;

// Head/body ceilings mirror the VM (Registry V2 G1: multi-MB publishes;
// anything larger is rejected before buffering).
#define HTTP_MAX_HEAD_BYTES (64 * 1024)
#define HTTP_MAX_BODY_BYTES (50 * 1024 * 1024)
// Listen defaults, matching `ServerLimits::default()` in the VM.
#define HTTP_DEFAULT_READ_MS 30000ULL
#define HTTP_DEFAULT_MAX_REQS_CONN 1000ULL
#define HTTP_DEFAULT_SHUTDOWN_MS 5000ULL
// Responses larger than this after a big request return heap to the OS
// (same 8 MB tripwire the VM uses after large publishes).
#define HTTP_TRIM_AFTER_BYTES (8 * 1024 * 1024)

typedef struct {
    uint64_t read_ms;
    uint64_t max_reqs_conn;
    uint64_t max_body_bytes;
    uint64_t shutdown_ms;
} http_limits;

static http_limits g_http_limits = {
    HTTP_DEFAULT_READ_MS,
    HTTP_DEFAULT_MAX_REQS_CONN,
    HTTP_MAX_BODY_BYTES,
    HTTP_DEFAULT_SHUTDOWN_MS,
};

static void http_limits_default(void) {
    g_http_limits.read_ms = HTTP_DEFAULT_READ_MS;
    g_http_limits.max_reqs_conn = HTTP_DEFAULT_MAX_REQS_CONN;
    g_http_limits.max_body_bytes = HTTP_MAX_BODY_BYTES;
    g_http_limits.shutdown_ms = HTTP_DEFAULT_SHUTDOWN_MS;
}

static int64_t http_monotonic_ms(void) {
    return zz_mono_now();
}

typedef struct {
    int     fd;
    int     state;
    char    read_buf[READ_BUF_SIZE];
    char    write_buf[WRITE_BUF_SIZE];
    int     read_pos;
    int     write_pos;
    int     response_len;
    int     keep_alive;
    // Step-2 dispatch state: grown head buffer when headers exceed
    // read_buf (NULL = using read_buf), exact Content-Length body
    // buffer, and the malloc'd response. All freed on free/reset.
    char   *head_dyn;
    size_t  head_len;
    size_t  head_cap;
    size_t  head_end;   // offset just past \r\n\r\n once found (0 = not yet)
    char   *body_buf;
    size_t  body_len;
    size_t  body_need;
    char   *wbuf;
    size_t  wlen;
    size_t  wpos;
    int     head_too_large; // sticky: headers exceeded the 64 KB cap
    int     body_truncated; // sticky: EOF before the full body arrived
    size_t  req_consumed;   // head bytes belonging to the dispatched request
    // Parsed request line, stashed at head time so the handler never
    // re-parses: method copy (verbs are short) + target span. Valid from
    // http_on_head until the next request on this connection.
    char    req_method[16];
    size_t  req_tgt_off;
    size_t  req_tgt_len;
    // Rate-limit key (peer address text; "unknown" if inet_ntop fails).
    char    peer[46];
    // Listen limits: per-read deadline (monotonic ms) and keep-alive
    // request count for this connection.
    int64_t  read_deadline_ms;
    uint64_t reqs_served;
    int      poll_idx; // macOS poll path: index into the pollfd array (-1 = unused)
} Connection;

// Per-thread connection pool: calloc'd once per worker thread; the
// main thread holds none (it only joins). Only touched slots fault,
// so RSS tracks live connections, not capacity.
static __thread Connection *t_conns = NULL;
static __thread int t_nconns = 0;
static volatile int g_http_server_running = 0;



// ---- Connection slot management (no malloc) ----

static int find_free_slot(void) {
    for (int i = 0; i < t_nconns; i++) {
        if (t_conns[i].fd == -1) return i;
    }
    return -1;
}

static void http_note_read(Connection *c) {
    c->read_deadline_ms = http_monotonic_ms() + (int64_t)g_http_limits.read_ms;
}

static Connection* alloc_connection(int fd) {
    int idx = find_free_slot();
    if (idx < 0) return NULL;
    Connection *c = &t_conns[idx];
    c->fd = fd;
    c->state = CONN_READING;  // Start in READING state
    c->read_pos = 0;
    c->write_pos = 0;
    c->response_len = 0;
    c->keep_alive = 0;
    c->head_dyn = NULL;
    c->head_len = 0;
    c->head_cap = 0;
    c->head_end = 0;
    c->body_buf = NULL;
    c->body_len = 0;
    c->body_need = 0;
    c->wbuf = NULL;
    c->wlen = 0;
    c->wpos = 0;
    c->head_too_large = 0;
    c->body_truncated = 0;
    c->req_consumed = 0;
    c->peer[0] = '\0';
    c->reqs_served = 0;
    c->poll_idx = -1;
    http_note_read(c);
    return c;
}

// Release per-request dynamic buffers (idempotent: safe on reset paths).
static void http_conn_free_dyn(Connection *c) {
    if (c->head_dyn) { free(c->head_dyn); c->head_dyn = NULL; }
    if (c->body_buf) { free(c->body_buf); c->body_buf = NULL; }
    if (c->wbuf) { free(c->wbuf); c->wbuf = NULL; }
    c->head_len = 0;
    c->head_cap = 0;
    c->head_end = 0;
    c->body_len = 0;
    c->body_need = 0;
    c->wlen = 0;
    c->wpos = 0;
    c->head_too_large = 0;
    c->body_truncated = 0;
    c->req_consumed = 0;
}

static void free_connection(Connection *c) {
    if (c->fd >= 0) {
        // fprintf(stderr, "closing fd=%d\n", c->fd);
        zz_close_socket(c->fd);
        c->fd = -1;
    }
    http_conn_free_dyn(c);
    c->state = CONN_CLOSED;
    c->read_pos = 0;
    c->write_pos = 0;
    c->response_len = 0;
}

static void init_connections(void) {
    for (int i = 0; i < t_nconns; i++) {
        t_conns[i].fd = -1;
        t_conns[i].state = CONN_CLOSED;
        t_conns[i].read_pos = 0;
        t_conns[i].write_pos = 0;
        t_conns[i].response_len = 0;
        t_conns[i].keep_alive = 0;
        t_conns[i].poll_idx = -1;
    }
}

// ---- Non-blocking helpers ----

static void set_nonblock(int fd) {
    zz_set_nonblock(fd);
}

// ---- HTTP head/body buffering (Step-2 true-AOT dispatch) ----
//
// The static read_buf serves heads up to 8 KB on the fast path; larger
// header blocks grow a dynamic buffer up to HTTP_MAX_HEAD_BYTES (431
// beyond, mirroring the VM). Bodies buffer exactly Content-Length bytes
// up to max_body_bytes (413 beyond). Truncated bodies (EOF first)
// reply 400. Request parsing + ZZ dispatch live after the http natives
// below (they need the route table); the entry points are fwd-declared.
static void http_on_head(Connection *c);
static void http_run_handler(Connection *c);
static void http_reply(Connection *c, long status, const char *body, size_t body_len);

// Active head bytes: dynamic buffer when grown, else read_buf/read_pos.
static const char *http_head_buf(Connection *c) {
    return c->head_dyn ? c->head_dyn : c->read_buf;
}

static size_t http_head_len(Connection *c) {
    return c->head_dyn ? c->head_len : (size_t)c->read_pos;
}

// Offset just past the first \r\n\r\n, or 0 when incomplete.
static size_t http_head_end(const char *buf, size_t len) {
    if (len < 4) return 0;
    void *end = zz_memmem(buf, len, "\r\n\r\n", 4);
    if (!end) return 0;
    return (size_t)((const char *)end - buf) + 4;
}

// Append fresh socket bytes to the head buffer, growing past read_buf up
// to the cap. Returns 1 with head_end set when the head is complete,
// 0 while incomplete, -1 when the cap is exceeded (caller replies 431).
static int http_head_append(Connection *c, const char *data, size_t n) {
    size_t cur = http_head_len(c);
    if (cur + n > HTTP_MAX_HEAD_BYTES) {
        c->head_too_large = 1;
        return -1;
    }
    if (!c->head_dyn && cur + n <= READ_BUF_SIZE - 1) {
        memcpy(c->read_buf + cur, data, n);
        c->read_pos = (int)(cur + n);
        c->read_buf[c->read_pos] = '\0';
    } else {
        size_t need = cur + n + 1;
        size_t cap = c->head_cap ? c->head_cap : 16384;
        while (cap < need) cap *= 2;
        if (cap > HTTP_MAX_HEAD_BYTES + 1) cap = HTTP_MAX_HEAD_BYTES + 1;
        char *nb = (char *)realloc(c->head_dyn, cap);
        if (!nb) {
            c->head_too_large = 1;
            return -1;
        }
        if (!c->head_dyn) memcpy(nb, c->read_buf, cur);
        memcpy(nb + cur, data, n);
        c->head_dyn = nb;
        c->head_cap = cap;
        c->head_len = cur + n;
        c->head_dyn[c->head_len] = '\0';
    }
    size_t end = http_head_end(http_head_buf(c), http_head_len(c));
    if (end > 0) {
        c->head_end = end;
        return 1;
    }
    return 0;
}

// Parse "METHOD TARGET HTTP/x" from the head. Returns 1 with borrowed
// method/target spans (method must be A-Z alpha, like the old static
// server's validation; the VM is looser but every real client sends a
// token here and garbage gets a clean 400).
static int http_parse_request_line(const char *head, size_t head_end,
                                   const char **method, size_t *method_len,
                                   const char **target, size_t *target_len) {
    size_t eol = 0;
    while (eol + 1 < head_end && !(head[eol] == '\r' && head[eol + 1] == '\n')) eol++;
    if (eol + 1 >= head_end) return 0;
    // " HTTP/" marker before EOL, method/target split on spaces.
    size_t hs = 0;
    int found = 0;
    for (size_t j = 0; j + 6 <= eol; j++) {
        if (memcmp(head + j, " HTTP/", 6) == 0) { hs = j; found = 1; break; }
    }
    // " HTTP/" marker before EOL: the space AT hs ends the target, an
    // earlier space ends the method.
    if (!found || hs == 0) return 0;
    size_t sp = hs;
    while (sp > 0 && head[sp - 1] != ' ') sp--;
    // Method is [0, sp-1), target is [sp, hs); both non-empty.
    if (sp < 2 || sp >= hs) return 0;
    for (size_t k = 0; k < sp - 1; k++) {
        if (head[k] < 'A' || head[k] > 'Z') return 0;
    }
    *method = head;
    *method_len = sp - 1;
    *target = head + sp;
    *target_len = hs - sp;
    return 1;
}

// ---- Connection state machine ----

static void connection_to_reading(Connection *c) {
    c->state = CONN_READING;
}

static void connection_to_closed(Connection *c) {
    free_connection(c);
}

// ---- Process connection in current state ----

static void process_connection(Connection *c) {
    switch (c->state) {
        case CONN_READING:
            // Head bytes accumulate in read_from_socket; when the
            // terminator lands, http_on_head parses + transitions
            // (direct dispatch, body wait, or error reply).
            if (c->head_end > 0) {
                http_on_head(c);
            } else if (c->head_too_large) {
                http_reply(c, 431, "headers too large", 17);
            }
            break;
        case CONN_READING_BODY:
            if (c->body_truncated) {
                http_reply(c, 400, "truncated body", 14);
            } else if (c->body_len >= c->body_need) {
                http_run_handler(c);
            }
            break;
        case CONN_WRITING:
        case CONN_KEEP_ALIVE:
            // Handled in main loop write phase
            break;
        default:
            break;
    }
}

// ---- Read from socket (state-aware) ----

// Returns 1 while the connection is alive (more reads may follow),
// 0 when it died and the caller should drop it. EOF closes the slot
// immediately: the old code returned 0 without closing, so every
// client-closed keep-alive connection leaked its pool slot forever
// (a dead peer can never reuse it).
//   - head EOF: nothing to answer (complete heads dispatch eagerly,
//     so no pending request exists) → close.
//   - body EOF with a COMPLETE body: still dispatch (covers TCP
//     half-close, where the peer shut down writes but reads our reply).
//   - body EOF with a partial body: it can never complete → close.
// Closed fds leave epoll by themselves on Linux; callers also DEL.
static int read_from_socket(Connection *c) {
    if (c->fd < 0) return 0;
    if (c->state == CONN_READING_BODY) {
        // Append straight into the exact-size body buffer.
        size_t room = c->body_need - c->body_len;
        if (room == 0) return 1;
        ssize_t n = zz_sock_read(c->fd, c->body_buf + c->body_len, room);
        if (n > 0) {
            c->body_len += (size_t)n;
            http_note_read(c);
            return 1;
        }
        if (n == 0) {
            if (c->body_len >= c->body_need) return 1; // half-close: dispatch
            connection_to_closed(c);
            return 0;
        }
        if (zz_socket_errno() == ZZ_EAGAIN || zz_socket_errno() == ZZ_EWOULDBLOCK)
            return 1;
        connection_to_closed(c);
        return 0;
    }
    // Head phase: fill the static buffer, growing past it when needed.
    char tmp[8192];
    ssize_t n = zz_sock_read(c->fd, tmp, sizeof tmp);
    if (n > 0) {
        int rc = http_head_append(c, tmp, (size_t)n);
        http_note_read(c);
        if (rc < 0) return 1; // cap exceeded; process_connection replies 431
        return 1;
    }
    if (n == 0) {
        connection_to_closed(c); // client closed: free the slot now
        return 0;
    }
    if (zz_socket_errno() == ZZ_EAGAIN || zz_socket_errno() == ZZ_EWOULDBLOCK)
        return 1;
    connection_to_closed(c);
    return 0;
}

// ---- Write to socket ----

// True while response bytes remain unsent (dynamic wbuf when the
// dispatcher built one, else the legacy static buffer).
static int http_write_pending(Connection *c) {
    if (c->wbuf) return c->wpos < c->wlen;
    return c->write_pos < c->response_len;
}

static int write_to_socket(Connection *c) {
    if (c->wbuf) {
        if (c->wpos >= c->wlen) return 1;
        ssize_t n = zz_sock_write(c->fd, c->wbuf + c->wpos, c->wlen - c->wpos);
        if (n > 0) {
            c->wpos += (size_t)n;
            return 1;
        }
        if (n == 0) return 0;
        if (zz_socket_errno() == ZZ_EAGAIN || zz_socket_errno() == ZZ_EWOULDBLOCK)
            return 1;
        return 0;
    }
    int remaining = c->response_len - c->write_pos;
    if (remaining <= 0) return 1;
    ssize_t n = zz_sock_write(c->fd, c->write_buf + c->write_pos, remaining);
    if (n > 0) {
        c->write_pos += (int)n;
        return 1;
    } else if (n == 0) {
        return 0;
    } else {
        if (zz_socket_errno() == ZZ_EAGAIN || zz_socket_errno() == ZZ_EWOULDBLOCK)
            return 1;
        return 0;
    }
}

// Drop clean file-backed TEXT pages of cold dependencies (libcurl, TLS,
// sqlite trees). Linked for fetch/sql features the hot serve path never
// calls; their constructors fault ~1 MB of tables at load. DONTNEED on
// clean pages is transparent: any later use (e.g. a handler calling
// fetch) re-faults from disk automatically.
//
// TEXT ONLY (`r-xp`). Read-only is not enough: RELRO segments (`.fini_array`,
// `.data.rel.ro`, GOT) are mapped `r--p` but carry load-time relocations,
// i.e. they are private DIRTY pages. Discarding one reverts it to link-time
// bytes on next fault — that zeroed libcurl's relocated `.fini_array` back
// to `0xd0e0` and segfaulted every `http.listen` program at exit (in
// `_dl_fini`). Writable mappings are discarded content, same reason.
// Anonymous mappings ([heap], [stack], [vdso], ...) have no '/' pathname
// and are skipped the same way.
#ifdef __linux__
static void http_cold_dep_trim(void) {
    static const char *const cold[] = {
        "libcurl.", "libssl.", "libcrypto.", "libsqlite3.",
        "libnghttp", "libngtcp2", "libssh2.", "libidn2.",
        "ld.so.cache", "locale-archive", "gconv/", NULL,
    };
    FILE *maps = fopen("/proc/self/maps", "r");
    if (!maps) return;
    char line[512];
    while (fgets(line, sizeof line, maps)) {
        unsigned long lo = 0, hi = 0;
        char perms[8] = "";
        if (sscanf(line, "%lx-%lx %7s", &lo, &hi, perms) != 3 || hi <= lo) continue;
        // Executable text, never relocation-dirtied (perms[1] == 'w'
        // covers rw-p/rw-s/rwxp), file-backed (space-slash pathname).
        if (perms[0] != 'r' || perms[1] == 'w' || perms[2] != 'x') continue;
        if (!strstr(line, " /")) continue;
        int hit = 0;
        for (int i = 0; cold[i] && !hit; i++) {
            if (strstr(line, cold[i])) hit = 1;
        }
        if (hit) madvise((void *)lo, (size_t)(hi - lo), MADV_DONTNEED);
    }
    fclose(maps);
}
#endif

// ---- Get CPU core count ----

static int get_cpu_count(void) {
#ifdef ZZ_OS_WINDOWS
    SYSTEM_INFO si;
    GetSystemInfo(&si);
    int n = (int)si.dwNumberOfProcessors;
    return (n > 0) ? n : 4;
#else
    long n = sysconf(_SC_NPROCESSORS_ONLN);
    return (n > 0) ? (int)n : 4;
#endif
}

// ---- Graceful shutdown (SIGINT/SIGTERM) ----
// First signal starts a drain bounded by listen_cfg.shutdown_ms; a second
// signal force-exits so a wedged keep-alive client cannot trap Ctrl+C.
// POSIX-only: the AOT HTTP server itself is Linux-only, but the runtime
// still has to compile on Windows/macOS.
static volatile int g_http_shutdown_requested = 0;
static atomic_int g_http_shutdown_signals = 0;

#if defined(ZZ_OS_WINDOWS)
#include <windows.h>
#include <stdlib.h>  // for _exit (Microsoft extension, used on Windows)

static BOOL WINAPI http_console_ctrl_handler(DWORD ctrl_type) {
    (void)ctrl_type;
    g_http_shutdown_requested = 1;
    if (atomic_fetch_add_explicit(&g_http_shutdown_signals, 1, memory_order_relaxed) + 1 >= 2)
        _exit(130);
    return TRUE;
}
#else
#include <signal.h>

static void http_shutdown_handler(int sig) {
    (void)sig;
    g_http_shutdown_requested = 1;
    if (atomic_fetch_add_explicit(&g_http_shutdown_signals, 1, memory_order_relaxed) + 1 >= 2)
        _exit(130);
}
#endif

static void http_install_shutdown_handlers(void) {
#ifdef ZZ_OS_WINDOWS
    SetConsoleCtrlHandler(http_console_ctrl_handler, TRUE);
#else
    signal(SIGINT, http_shutdown_handler);
    signal(SIGTERM, http_shutdown_handler);
#endif
}

// ---- Epoll worker loop (runs in each pthread) ----
// Linux-only: epoll exists nowhere else. Other targets (macOS, Windows)
// get a clear runtime error instead of a compile wall — the AOT HTTP
// server never supported them; plain `zz run` (VM) remains the portable
// path. Thread-safety: workers share the route table and interned
// strings read-only (registration finishes before threads spawn); ARC
// is atomic, the intern table is mutex'd, and all request scratch is
// thread-local. No worker touches another's pool.
typedef struct { int listen_fd; int worker_id; } http_worker_arg;

static int http_worker_has_active(void) {
    for (int i = 0; i < t_nconns; i++) {
        if (t_conns[i].fd >= 0) return 1;
    }
    return 0;
}

#if defined(__linux__)
// ---- Epoll worker loop (Linux) ----
static void *worker_loop_linux(void *arg) {
    int listen_fd = ((http_worker_arg *)arg)->listen_fd;
    int worker_id = ((http_worker_arg *)arg)->worker_id;
    free(arg);

    t_conns = (Connection *)calloc((size_t)HTTP_WORKER_SLOTS, sizeof(Connection));
    if (!t_conns) {
        fprintf(stderr, "worker %d: connection pool calloc failed\n", worker_id);
        return NULL;
    }
    t_nconns = HTTP_WORKER_SLOTS;
    init_connections();
    int epfd = epoll_create1(EPOLL_CLOEXEC);
    if (epfd < 0) {
        fprintf(stderr, "worker %d: epoll_create1 failed: %s\n", worker_id, strerror(errno));
        return NULL;
    }

    struct epoll_event ev;
    ev.events = EPOLLIN | EPOLLET;
    ev.data.ptr = NULL;
    if (epoll_ctl(epfd, EPOLL_CTL_ADD, listen_fd, &ev) < 0) {
        fprintf(stderr, "worker %d: epoll_ctl ADD listen_fd failed: %s\n", worker_id, strerror(errno));
        zz_close_socket(epfd);
        return NULL;
    }

    struct epoll_event events[MAX_EVENTS];
    int64_t shutdown_deadline = 0;
    int shutdown_started = 0;

    while (g_http_server_running) {
        int64_t now = http_monotonic_ms();
        for (int s = 0; s < t_nconns; s++) {
            Connection *sc = &t_conns[s];
            if (sc->fd < 0) continue;
            if (sc->state != CONN_READING && sc->state != CONN_READING_BODY
                && sc->state != CONN_KEEP_ALIVE) continue;
            if (now < sc->read_deadline_ms) continue;
            int dead_fd = sc->fd;
            connection_to_closed(sc);
            epoll_ctl(epfd, EPOLL_CTL_DEL, dead_fd, NULL);
        }

        if (g_http_shutdown_requested) {
            if (!shutdown_started) {
                shutdown_started = 1;
                shutdown_deadline = http_monotonic_ms() + (int64_t)g_http_limits.shutdown_ms;
            }
            if (!http_worker_has_active() || http_monotonic_ms() >= shutdown_deadline) break;
        }

        int poll_ms = 500;
        if (g_http_limits.read_ms < (uint64_t)poll_ms) poll_ms = (int)g_http_limits.read_ms;
        if (poll_ms < 1) poll_ms = 1;
        int nfds = epoll_wait(epfd, events, MAX_EVENTS, poll_ms);
        if (nfds < 0) {
            if (errno == EINTR) continue;
            break;
        }

        for (int i = 0; i < nfds; i++) {
            void *ptr = events[i].data.ptr;
            uint32_t revents = events[i].events;

            if (ptr == NULL) {
                if (g_http_shutdown_requested) continue;
                while (1) {
                    struct sockaddr_in client_addr;
                    socklen_t client_len = sizeof(client_addr);
                    int client_fd = zz_accept(listen_fd, (struct sockaddr *)&client_addr, &client_len);
                    if (client_fd < 0) break;

                    int flag = 1;
                    zz_setsockopt(client_fd, IPPROTO_TCP, TCP_NODELAY, &flag, sizeof(flag));
                    zz_setsockopt(client_fd, SOL_SOCKET, SO_KEEPALIVE, &flag, sizeof(flag));

                    Connection *c = alloc_connection(client_fd);
                    if (!c) {
                        zz_close_socket(client_fd);
                        continue;
                    }
                    if (!inet_ntop(AF_INET, &client_addr.sin_addr, c->peer, sizeof c->peer)) {
                        snprintf(c->peer, sizeof c->peer, "%s", "unknown");
                    }

                    set_nonblock(client_fd);
                    struct epoll_event cev;
                    cev.events = EPOLLIN | EPOLLET;
                    cev.data.ptr = c;
                    if (epoll_ctl(epfd, EPOLL_CTL_ADD, client_fd, &cev) < 0) {
                        free_connection(c);
                        continue;
                    }
                }
            } else {
                Connection *c = (Connection *)ptr;
                int fd = c->fd;
                if (fd < 0) continue;

                if (revents & (EPOLLERR | EPOLLHUP)) {
                    connection_to_closed(c);
                    epoll_ctl(epfd, EPOLL_CTL_DEL, fd, NULL);
                    continue;
                }

                if (revents & EPOLLIN) {
                    while (read_from_socket(c)) {
                        if (c->state == CONN_KEEP_ALIVE) {
                            connection_to_reading(c);
                        }
                        process_connection(c);
                        if (c->state != CONN_READING && c->state != CONN_KEEP_ALIVE
                            && c->state != CONN_READING_BODY) {
                            break;
                        }
                    }
                    if (c->fd < 0) continue;
                }

                for (int pipeline = 0; pipeline < 16 && c->state == CONN_WRITING; pipeline++) {
                    while (http_write_pending(c)) {
                        int written = write_to_socket(c);
                        if (!written) {
                            connection_to_closed(c);
                            epoll_ctl(epfd, EPOLL_CTL_DEL, fd, NULL);
                            break;
                        }
                    }
                    if (c->fd >= 0 && !http_write_pending(c)) {
                        if (!c->keep_alive) {
                            connection_to_closed(c);
                            epoll_ctl(epfd, EPOLL_CTL_DEL, fd, NULL);
                        } else {
                            size_t total = http_head_len(c);
                            size_t leftover = (total > c->req_consumed)
                                ? total - c->req_consumed
                                : 0;
                            const char *hbuf = http_head_buf(c);
                            if (leftover > 0 && leftover < READ_BUF_SIZE) {
                                memmove(c->read_buf, hbuf + c->req_consumed, leftover);
                                if (c->head_dyn) { free(c->head_dyn); c->head_dyn = NULL; }
                                c->read_pos = (int)leftover;
                                c->read_buf[c->read_pos] = '\0';
                                c->head_len = 0;
                                c->head_cap = 0;
                            } else if (leftover > 0) {
                                if (!c->head_dyn) {
                                    c->head_dyn = (char *)malloc(leftover + 1);
                                    if (c->head_dyn) {
                                        memcpy(c->head_dyn, hbuf + c->req_consumed, leftover);
                                        c->head_dyn[leftover] = '\0';
                                    } else { leftover = 0; }
                                } else {
                                    memmove(c->head_dyn, hbuf + c->req_consumed, leftover);
                                    c->head_dyn[leftover] = '\0';
                                    if (c->head_cap > 16384) {
                                        char *nb = (char *)realloc(c->head_dyn, leftover + 1);
                                        if (nb) { c->head_dyn = nb; c->head_cap = leftover + 1; }
                                    }
                                }
                                c->head_len = leftover;
                                c->read_pos = 0;
                            } else {
                                http_conn_free_dyn(c);
                                c->read_pos = 0;
                            }
                            if (c->wbuf) { free(c->wbuf); c->wbuf = NULL; }
                            c->wlen = 0;
                            c->wpos = 0;
                            if (c->body_buf) { free(c->body_buf); c->body_buf = NULL; }
                            c->body_len = 0;
                            c->body_need = 0;
                            c->head_end = 0;
                            c->head_too_large = 0;
                            c->body_truncated = 0;
                            c->write_pos = 0;
                            c->response_len = 0;
                            c->req_consumed = 0;
                            int pipelined = 0;
                            if (leftover > 0) {
                                size_t hend = http_head_end(http_head_buf(c), http_head_len(c));
                                if (hend > 0) {
                                    c->head_end = hend;
                                    c->state = CONN_READING;
                                    process_connection(c);
                                    pipelined = (c->fd >= 0
                                        && (c->state == CONN_WRITING || c->state == CONN_READING_BODY));
                                } else { c->state = CONN_KEEP_ALIVE; }
                            } else { c->state = CONN_KEEP_ALIVE; }
                            http_note_read(c);
                            struct epoll_event cev;
                            cev.events = EPOLLIN | EPOLLET;
                            cev.data.ptr = c;
                            epoll_ctl(epfd, EPOLL_CTL_MOD, fd, &cev);
                            if (pipelined) continue;
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }

    zz_close_socket(epfd);
    return NULL;
}
#endif

// ---- Poll worker loop (macOS / POSIX) ----
// poll() is available on both Linux and macOS; we use it on macOS since
// epoll is Linux-only. The semantics are level-triggered, so we re-arm
// reads/writes every iteration — slightly more syscalls than epoll but
// behavior-identical for our connection pool.
#if defined(__APPLE__)
static void *worker_loop_poll(void *arg) {
    int listen_fd = ((http_worker_arg *)arg)->listen_fd;
    int worker_id = ((http_worker_arg *)arg)->worker_id;
    free(arg);

    t_conns = (Connection *)calloc((size_t)HTTP_WORKER_SLOTS, sizeof(Connection));
    if (!t_conns) {
        fprintf(stderr, "worker %d: connection pool calloc failed\n", worker_id);
        return NULL;
    }
    t_nconns = HTTP_WORKER_SLOTS;
    init_connections();

    int64_t shutdown_deadline = 0;
    int shutdown_started = 0;

    while (g_http_server_running) {
        int64_t now = http_monotonic_ms();
        // Enforce read_ms on idle/partial requests.
        for (int s = 0; s < t_nconns; s++) {
            Connection *sc = &t_conns[s];
            if (sc->fd < 0) continue;
            if (sc->state != CONN_READING && sc->state != CONN_READING_BODY
                && sc->state != CONN_KEEP_ALIVE) continue;
            if (now < sc->read_deadline_ms) continue;
            connection_to_closed(sc);
        }

        if (g_http_shutdown_requested) {
            if (!shutdown_started) {
                shutdown_started = 1;
                shutdown_deadline = http_monotonic_ms() + (int64_t)g_http_limits.shutdown_ms;
            }
            int active = 0;
            for (int s = 0; s < t_nconns; s++) if (t_conns[s].fd >= 0) active = 1;
            if (!active || http_monotonic_ms() >= shutdown_deadline) break;
        }

        // Build the pollfd array from live connection slots + listen fd.
        struct pollfd fds[HTTP_WORKER_SLOTS + 1];
        int nfds = 0;
        fds[nfds].fd = listen_fd;
        fds[nfds].events = POLLIN;
        fds[nfds].revents = 0;
        nfds++;
        int listen_idx = 0;
        for (int s = 0; s < t_nconns; s++) {
            Connection *sc = &t_conns[s];
            if (sc->fd < 0) continue;
            short events = 0;
            if (sc->state == CONN_READING || sc->state == CONN_READING_BODY
                || sc->state == CONN_KEEP_ALIVE) events |= POLLIN;
            if (sc->state == CONN_WRITING) events |= POLLOUT;
            if (!events) continue;
            fds[nfds].fd = sc->fd;
            fds[nfds].events = events;
            fds[nfds].revents = 0;
            sc->poll_idx = nfds;  // back-reference for O(1) del/mod
            nfds++;
        }

        int poll_ms = 500;
        if (g_http_limits.read_ms < (uint64_t)poll_ms) poll_ms = (int)g_http_limits.read_ms;
        if (poll_ms < 1) poll_ms = 1;
        int nready = poll(fds, (nfds_t)nfds, poll_ms);
        if (nready < 0) {
            if (errno == EINTR) continue;
            break;
        }

        // Listen fd readable -> accept all pending.
        if (fds[listen_idx].revents & POLLIN) {
            if (g_http_shutdown_requested) { /* drain existing conns only */ }
            else {
                while (1) {
                    struct sockaddr_in client_addr;
                    socklen_t client_len = sizeof(client_addr);
                    int client_fd = zz_accept(listen_fd, (struct sockaddr *)&client_addr, &client_len);
                    if (client_fd < 0) break;

                    int flag = 1;
                    zz_setsockopt(client_fd, IPPROTO_TCP, TCP_NODELAY, &flag, sizeof(flag));
                    zz_setsockopt(client_fd, SOL_SOCKET, SO_KEEPALIVE, &flag, sizeof(flag));

                    Connection *c = alloc_connection(client_fd);
                    if (!c) { zz_close_socket(client_fd); continue; }
                    if (!inet_ntop(AF_INET, &client_addr.sin_addr, c->peer, sizeof c->peer)) {
                        snprintf(c->peer, sizeof c->peer, "%s", "unknown");
                    }
                    set_nonblock(client_fd);
                }
            }
        }

        // Process client events.
        for (int s = 0; s < t_nconns; s++) {
            Connection *c = &t_conns[s];
            if (c->fd < 0 || c->poll_idx < 0) continue;
            struct pollfd *pfd = &fds[c->poll_idx];
            c->poll_idx = -1; // consume
            short revents = pfd->revents;

            if (revents & (POLLERR | POLLHUP | POLLNVAL)) {
                connection_to_closed(c);
                continue;
            }

            if (revents & POLLIN) {
                while (read_from_socket(c)) {
                    if (c->state == CONN_KEEP_ALIVE) connection_to_reading(c);
                    process_connection(c);
                    if (c->state != CONN_READING && c->state != CONN_KEEP_ALIVE
                        && c->state != CONN_READING_BODY) break;
                }
                if (c->fd < 0) continue;
            }

            if (c->fd >= 0 && (revents & POLLOUT) && c->state == CONN_WRITING) {
                for (int pipeline = 0; pipeline < 16 && c->state == CONN_WRITING; pipeline++) {
                    while (http_write_pending(c)) {
                        int written = write_to_socket(c);
                        if (!written) { connection_to_closed(c); break; }
                    }
                    if (c->fd < 0) break;
                    if (!http_write_pending(c)) {
                        if (!c->keep_alive) { connection_to_closed(c); }
                        else {
                            size_t total = http_head_len(c);
                            size_t leftover = (total > c->req_consumed)
                                ? total - c->req_consumed : 0;
                            const char *hbuf = http_head_buf(c);
                            if (leftover > 0 && leftover < READ_BUF_SIZE) {
                                memmove(c->read_buf, hbuf + c->req_consumed, leftover);
                                if (c->head_dyn) { free(c->head_dyn); c->head_dyn = NULL; }
                                c->read_pos = (int)leftover;
                                c->read_buf[c->read_pos] = '\0';
                                c->head_len = 0; c->head_cap = 0;
                            } else if (leftover > 0) {
                                if (!c->head_dyn) {
                                    c->head_dyn = (char *)malloc(leftover + 1);
                                    if (c->head_dyn) {
                                        memcpy(c->head_dyn, hbuf + c->req_consumed, leftover);
                                        c->head_dyn[leftover] = '\0';
                                    } else { leftover = 0; }
                                } else {
                                    memmove(c->head_dyn, hbuf + c->req_consumed, leftover);
                                    c->head_dyn[leftover] = '\0';
                                    if (c->head_cap > 16384) {
                                        char *nb = (char *)realloc(c->head_dyn, leftover + 1);
                                        if (nb) { c->head_dyn = nb; c->head_cap = leftover + 1; }
                                    }
                                }
                                c->head_len = leftover; c->read_pos = 0;
                            } else { http_conn_free_dyn(c); c->read_pos = 0; }
                            if (c->wbuf) { free(c->wbuf); c->wbuf = NULL; }
                            c->wlen = 0; c->wpos = 0;
                            if (c->body_buf) { free(c->body_buf); c->body_buf = NULL; }
                            c->body_len = 0; c->body_need = 0;
                            c->head_end = 0; c->head_too_large = 0;
                            c->body_truncated = 0;
                            c->write_pos = 0; c->response_len = 0; c->req_consumed = 0;
                            int pipelined = 0;
                            if (leftover > 0) {
                                size_t hend = http_head_end(http_head_buf(c), http_head_len(c));
                                if (hend > 0) {
                                    c->head_end = hend; c->state = CONN_READING;
                                    process_connection(c);
                                    pipelined = (c->fd >= 0
                                        && (c->state == CONN_WRITING || c->state == CONN_READING_BODY));
                                } else { c->state = CONN_KEEP_ALIVE; }
                            } else { c->state = CONN_KEEP_ALIVE; }
                            http_note_read(c);
                            if (pipelined) continue;
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }

    return NULL;
}
#endif

// ---- Main server startup: one process, one thread per CPU ----
// The worker loops (epoll on Linux, poll on other POSIX) are POSIX-only;
// Windows AOT runs a single-threaded blocking accept loop in spawn_workers below.
#ifndef ZZ_OS_WINDOWS
static int spawn_workers(int listen_fd, int port) {
    (void)port;
    int workers = get_cpu_count();
    zz_thrd_t *threads = (zz_thrd_t *)calloc((size_t)workers, sizeof(zz_thrd_t));
    if (!threads) return -1;
    int launched = 0;
    for (int w = 0; w < workers; w++) {
        http_worker_arg *a = (http_worker_arg *)malloc(sizeof(http_worker_arg));
        if (!a) break;
        a->listen_fd = listen_fd;
        a->worker_id = w;
#if defined(__linux__)
        if (zz_thrd_create(&threads[w], worker_loop_linux, a) != 0) {
#elif defined(__APPLE__) || defined(__FreeBSD__) || defined(__OpenBSD__) || defined(__NetBSD__) || defined(__DragonFly__)
        if (zz_thrd_create(&threads[w], worker_loop_poll, a) != 0) {
#else
        // Unknown POSIX target: fall back to the poll-based worker loop
        // (epoll is Linux-only; poll is POSIX and available everywhere).
        if (zz_thrd_create(&threads[w], worker_loop_poll, a) != 0) {
#endif
            free(a);
            break;
        }
        launched++;
    }
    if (launched == 0) {
        free(threads);
        return -1;
    }
    // Join (blocks until killed): workers run until the process dies.
    for (int w = 0; w < launched; w++) zz_thrd_join(threads[w]);
    free(threads);
    return 0;
}
#else
static int spawn_workers(int listen_fd, int port) {
    (void)port;
    // Windows: single-threaded blocking accept loop. No epoll/poll on
    // Windows; accept one connection at a time, read, dispatch, write,
    // then close — mirroring the VM's rustls server model for Windows.
    while (g_http_server_running) {
        struct sockaddr_in client_addr;
        zz_socklen_t client_len = sizeof(client_addr);
        int client_fd = zz_accept(listen_fd, (struct sockaddr *)&client_addr, &client_len);
        if (client_fd < 0) {
            if (zz_socket_errno() == ZZ_EINTR) continue;
            break;
        }
        Connection *c = alloc_connection(client_fd);
        if (!c) { zz_close_socket(client_fd); continue; }
        set_nonblock(client_fd);
        while (g_http_server_running) {
            if (!read_from_socket(c)) break;
            process_connection(c);
            if (c->state != CONN_READING && c->state != CONN_KEEP_ALIVE
                && c->state != CONN_READING_BODY) break;
        }
        free_connection(c);
    }
    return 0;
}
#endif

// ---- HTTP routes + request/response natives (AOT) ----
//
// Route handlers ARE first-class here: AOT lowers closures to C function
// pointers (`zz_closure_make_ex`), so `http.test` (in-process dispatch)
// matches routes and calls them exactly like the VM does. The epoll
// workers (`zz_http_listen`) dispatch socket requests through the same
// table (true-AOT C handlers — no VM involved).

// Route table: method + pattern (+ `:param` segments / "*" wildcard) with
// the ZZ closure value (retained). Single global table: one server per
// process, same as the VM's single-interp discipline for `zz run`.
#define HTTP_MAX_ROUTES 64
#define HTTP_MAX_MIDDLEWARE 16
typedef struct {
    char *method;
    char *pattern;
    size_t plen;     // strlen(pattern) cached at registration (hot path)
    int has_param;   // pattern contains ':' or is "*" (needs dict match)
    zz_value handler;
    // Set at registration when lowering proves the handler closure never
    // references its request param: the socket fast path then skips
    // request-dict construction entirely (behavior-identical — the arg
    // is provably unread). http.test always builds the full request.
    int uses_req;
} http_route_entry;
static http_route_entry g_http_route_table[HTTP_MAX_ROUTES];
static int g_http_route_count = 0;
static zz_value g_http_middlewares[HTTP_MAX_MIDDLEWARE];
static int g_http_middleware_count = 0;
// Post-middleware: runs AFTER the handler (response-phase, like the VM's
// `http.pipe_post`). Registered via `zz_http_pipe_post`.
static zz_value g_http_post_middlewares[HTTP_MAX_MIDDLEWARE];
static int g_http_post_middleware_count = 0;
// Access-log flag for the socket serve path (http.log).
static int g_http_log_enabled = 0;

// Hijack routes: path + ZZ handler closure. Matched against WebSocket
// upgrade requests; on match the connection is handed off to the handler
// as a raw TCP stream (VM parity).
#define HTTP_MAX_HIJACK_ROUTES 16
typedef struct {
    char *pattern;
    size_t plen;
    zz_value handler;
} http_hijack_entry;
static http_hijack_entry g_http_hijack_table[HTTP_MAX_HIJACK_ROUTES];
static int g_http_hijack_count = 0;

// Rate limiter (http.rate_limit) — one token bucket per client key.
// Bounded like the VM (RATE_LIMIT_MAX_KEYS = 4096); a key flood resets
// the table rather than growing without bound, and lock failure fails
// open (a limiter must never turn into a 500).
#define HTTP_RATE_MAX_KEYS 4096
typedef struct {
    char key[46];       // IPv4/IPv6 text or "http.test"
    double tokens;
    int64_t last_ms;
    int used;
} http_rate_bucket;
static int g_http_rate_enabled = 0;
static uint64_t g_http_rate_max_requests = 0;
static uint64_t g_http_rate_window_ms = 0;
static http_rate_bucket g_http_rate_buckets[HTTP_RATE_MAX_KEYS];
static size_t g_http_rate_count = 0;
static zz_mtx_t g_http_rate_lock = ZZ_MTX_INIT;

// Returns 1 when the request is limited (and stores a Retry-After in
// seconds), 0 when admitted. Mirrors the VM bucket_take/check_rate_limit
// arithmetic exactly: lazy refill, one token per request, fail open.
static int http_rate_check(const char *key, uint64_t *retry_after) {
    if (!g_http_rate_enabled) return 0;
    if (!key) key = "";
    if (zz_mtx_lock(&g_http_rate_lock) != 0) return 0;

    int64_t now = http_monotonic_ms();
    size_t slot = HTTP_RATE_MAX_KEYS;
    for (size_t i = 0; i < g_http_rate_count; i++) {
        if (g_http_rate_buckets[i].used &&
            strncmp(g_http_rate_buckets[i].key, key, sizeof g_http_rate_buckets[i].key) == 0) {
            slot = i;
            break;
        }
    }
    if (slot == HTTP_RATE_MAX_KEYS) {
        if (g_http_rate_count >= HTTP_RATE_MAX_KEYS) {
            memset(g_http_rate_buckets, 0, sizeof g_http_rate_buckets);
            g_http_rate_count = 0;
        }
        slot = g_http_rate_count++;
        http_rate_bucket *nb = &g_http_rate_buckets[slot];
        snprintf(nb->key, sizeof nb->key, "%s", key);
        nb->tokens = (double)g_http_rate_max_requests;
        nb->last_ms = now;
        nb->used = 1;
    }

    http_rate_bucket *b = &g_http_rate_buckets[slot];
    int64_t elapsed = now - b->last_ms;
    if (elapsed > 0) {
        b->tokens = fmin(
            (double)g_http_rate_max_requests,
            b->tokens + (double)elapsed * (double)g_http_rate_max_requests /
                            (double)g_http_rate_window_ms);
        b->last_ms = now;
    }
    if (b->tokens >= 1.0) {
        b->tokens -= 1.0;
        zz_mtx_unlock(&g_http_rate_lock);
        return 0;
    }
    uint64_t wait_ms = (uint64_t)ceil(
        (1.0 - b->tokens) * (double)g_http_rate_window_ms /
        (double)g_http_rate_max_requests);
    // Match the VM's `wait_ms.div_ceil(1000).max(1)`: Retry-After must
    // round up, or a client retrying at the advertised second still
    // lands inside the exhausted window.
    uint64_t retry = wait_ms / 1000 + (wait_ms % 1000 != 0);
    if (retry == 0) retry = 1;
    *retry_after = retry;
    zz_mtx_unlock(&g_http_rate_lock);
    return 1;
}

// Reset the process-wide HTTP server state (routes, middlewares, static
// dirs, rate limiter, log flag). The AOT runtime models one active server
// per process (single global table — see the comment above), so creating
// a server starts a clean table instead of leaking the previous server's
// routes/limiter into the new one (VM parity: each `http.server()` value
// owns its state).
static void http_server_reset(void);

// zz_http_server(unused, err) — creates an HTTP server handle (int 0;
// routes live in the global table above). Starts a fresh table.
zz_value zz_http_server(zz_value unused, int *err) {
    (void)unused;
    *err = 0;
    http_server_reset();
    return zz_int(0);
}

// Static-dir table (AOT): prefix → directory root. `serve_dir` is prefix
// "/"; `serve_dir_at` registers scoped prefixes. Longest match wins.
#define HTTP_MAX_STATIC_DIRS 16
typedef struct {
    char *prefix;
    size_t plen;
    char *dir;
} http_static_dir;
static http_static_dir g_http_static_dirs[HTTP_MAX_STATIC_DIRS];
static int g_http_static_dir_count = 0;

// See the forward declaration above `zz_http_server`: drop every retained
// value and registration so a newly created server starts empty.
static void http_server_reset(void) {
    for (int i = 0; i < g_http_route_count; i++) {
        http_route_entry *e = &g_http_route_table[i];
        free(e->method);
        free(e->pattern);
        zz_release(&e->handler);
    }
    g_http_route_count = 0;
    for (int i = 0; i < g_http_middleware_count; i++) {
        zz_release(&g_http_middlewares[i]);
    }
    g_http_middleware_count = 0;
    for (int i = 0; i < g_http_post_middleware_count; i++) {
        zz_release(&g_http_post_middlewares[i]);
    }
    g_http_post_middleware_count = 0;
    for (int i = 0; i < g_http_static_dir_count; i++) {
        free(g_http_static_dirs[i].prefix);
        free(g_http_static_dirs[i].dir);
    }
    g_http_static_dir_count = 0;
    g_http_log_enabled = 0;
    for (int i = 0; i < g_http_hijack_count; i++) {
        free(g_http_hijack_table[i].pattern);
        zz_release(&g_http_hijack_table[i].handler);
    }
    g_http_hijack_count = 0;
    if (zz_mtx_lock(&g_http_rate_lock) == 0) {
        memset(g_http_rate_buckets, 0, sizeof g_http_rate_buckets);
        g_http_rate_count = 0;
        zz_mtx_unlock(&g_http_rate_lock);
    }
    g_http_rate_enabled = 0;
    g_http_rate_max_requests = 0;
    g_http_rate_window_ms = 0;
}

// Normalize a static prefix: leading `/`, no trailing `/` (root stays `/`).
static void http_normalize_prefix(char *dst, size_t cap, const char *src) {
    size_t n = strlen(src);
    if (n >= cap) n = cap - 1;
    memcpy(dst, src, n);
    dst[n] = '\0';
    if (n == 0 || dst[0] != '/') {
        memmove(dst + 1, dst, n + 1);
        dst[0] = '/';
        n++;
    }
    while (n > 1 && dst[n - 1] == '/') dst[--n] = '\0';
}

// zz_http_serve_dir_at(server, prefix, dir, err) — register scoped prefix.
zz_value zz_http_serve_dir_at(zz_value server, zz_value prefix, zz_value dir, int *err);

// zz_http_serve_dir(server, dir, err) — register prefix "/" static root.
zz_value zz_http_serve_dir(zz_value server, zz_value dir, int *err) {
    return zz_http_serve_dir_at(server, zz_str_static("/"), dir, err);
}

// zz_http_serve_dir_at(server, prefix, dir, err) — register scoped prefix.
zz_value zz_http_serve_dir_at(zz_value server, zz_value prefix, zz_value dir, int *err) {
    *err = 0;
    (void)server;
    if (prefix.tag != ZZ_STR || !prefix.s || dir.tag != ZZ_STR || !dir.s) {
        *err = 1;
        return zz_int(0);
    }
    if (g_http_static_dir_count >= HTTP_MAX_STATIC_DIRS) return zz_int(0);
    char *dcopy = zz_strndup(zz_str_cptr(dir.s), dir.s->len);
    char *pcopy = malloc(256);
    if (!dcopy || !pcopy) {
        free(dcopy);
        free(pcopy);
        *err = 1;
        return zz_int(0);
    }
    http_static_dir *d = &g_http_static_dirs[g_http_static_dir_count++];
    d->dir = dcopy;
    d->prefix = pcopy;
    http_normalize_prefix(d->prefix, 256, zz_str_cptr(prefix.s));
    d->plen = strlen(d->prefix);
    return zz_int(0);
}

// Shared route registration for GET/POST/PUT/DELETE (the codegen maps all
// four spellings here; the method is recorded per entry).
static zz_value http_route_add(const char *method, zz_value path, zz_value handler,
                               int uses_req, int *err) {
    *err = 0;
    if (path.tag != ZZ_STR || !path.s) return zz_int(0);
    if (g_http_route_count >= HTTP_MAX_ROUTES - 1) return zz_int(0);
    http_route_entry *e = &g_http_route_table[g_http_route_count++];
    e->method = zz_strndup(method, strlen(method));
    e->pattern = zz_strndup(zz_str_cptr(path.s), path.s->len);
    e->handler = zz_clone(handler);
    e->uses_req = uses_req;
    e->plen = strlen(e->pattern);
    e->has_param = (strchr(e->pattern, ':') != NULL || strcmp(e->pattern, "*") == 0);
    return zz_int(0);
}

// zz_http_route(server, method, path, handler, err) — validated
// single-entry routing. Unknown methods are a loud error (not a silently
// dropped route).
zz_value zz_http_route(zz_value server, zz_value method, zz_value path, zz_value handler, int *err) {
    (void)server;
    if (method.tag != ZZ_STR || !method.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.route: method must be a string"));
    }
    const char *m = zz_str_cptr(method.s);
    size_t mlen = method.s->len;
    // Upper-copy so `route(s, "get", …)` behaves like the VM (which
    // uppercases before matching). Methods are a few bytes; stack is fine.
    char up[16];
    const char *known = NULL;
    if (mlen < sizeof up) {
        for (size_t i = 0; i < mlen; i++) {
            char c = m[i];
            up[i] = (c >= 'a' && c <= 'z') ? (char)(c - 32) : c;
        }
        up[mlen] = '\0';
        if (mlen == 3 && memcmp(up, "GET", 3) == 0) known = "GET";
        else if (mlen == 4 && memcmp(up, "POST", 4) == 0) known = "POST";
        else if (mlen == 3 && memcmp(up, "PUT", 3) == 0) known = "PUT";
        else if (mlen == 6 && memcmp(up, "DELETE", 6) == 0) known = "DELETE";
        else if (mlen == 5 && memcmp(up, "PATCH", 5) == 0) known = "PATCH";
        else if (mlen == 4 && memcmp(up, "HEAD", 4) == 0) known = "HEAD";
        else if (mlen == 7 && memcmp(up, "OPTIONS", 7) == 0) known = "OPTIONS";
    }
    if (!known) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.route: unknown method (expected GET, POST, PUT, DELETE, PATCH, HEAD or OPTIONS)"));
    }
    return http_route_add(known, path, handler, 1, err);
}

// `_fast` twin of `zz_http_route`: same validation, flag off.
zz_value zz_http_route_fast(zz_value server, zz_value method, zz_value path, zz_value handler, int *err) {
    (void)server;
    if (method.tag != ZZ_STR || !method.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.route: method must be a string"));
    }
    const char *m = zz_str_cptr(method.s);
    size_t mlen = method.s->len;
    char up[16];
    const char *known = NULL;
    if (mlen < sizeof up) {
        for (size_t i = 0; i < mlen; i++) {
            char c = m[i];
            up[i] = (c >= 'a' && c <= 'z') ? (char)(c - 32) : c;
        }
        up[mlen] = '\0';
        if (mlen == 3 && memcmp(up, "GET", 3) == 0) known = "GET";
        else if (mlen == 4 && memcmp(up, "POST", 4) == 0) known = "POST";
        else if (mlen == 3 && memcmp(up, "PUT", 3) == 0) known = "PUT";
        else if (mlen == 6 && memcmp(up, "DELETE", 6) == 0) known = "DELETE";
        else if (mlen == 5 && memcmp(up, "PATCH", 5) == 0) known = "PATCH";
        else if (mlen == 4 && memcmp(up, "HEAD", 4) == 0) known = "HEAD";
        else if (mlen == 7 && memcmp(up, "OPTIONS", 7) == 0) known = "OPTIONS";
    }
    if (!known) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.route: unknown method (expected GET, POST, PUT, DELETE, PATCH, HEAD or OPTIONS)"));
    }
    return http_route_add(known, path, handler, 0, err);
}

// zz_http_route_get(server, path, handler, err) — records method+pattern+closure.
zz_value zz_http_route_get(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    return http_route_add("GET", path, handler, 1, err);
}

// zz_http_route_post/put/delete — same table, own method.
zz_value zz_http_route_post(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    return http_route_add("POST", path, handler, 1, err);
}

zz_value zz_http_route_put(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    return http_route_add("PUT", path, handler, 1, err);
}

zz_value zz_http_route_delete(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    return http_route_add("DELETE", path, handler, 1, err);
}

// `_fast` twins: identical registration, but the handler provably ignores
// its request argument (set by lowering analysis), so the socket fast
// path may skip request-dict construction. Behavior-identical by proof.
zz_value zz_http_route_get_fast(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    return http_route_add("GET", path, handler, 0, err);
}
zz_value zz_http_route_post_fast(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    return http_route_add("POST", path, handler, 0, err);
}
zz_value zz_http_route_put_fast(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    return http_route_add("PUT", path, handler, 0, err);
}
zz_value zz_http_route_delete_fast(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    return http_route_add("DELETE", path, handler, 0, err);
}

// zz_http_hijack(server, path, handler, err) — register a WebSocket
// upgrade hijack route. On a matching GET with `Upgrade: websocket`, the
// connection is handed off to `handler` as a raw TCP stream (VM parity).
zz_value zz_http_hijack(zz_value server, zz_value path, zz_value handler, int *err) {
    (void)server;
    *err = 0;
    if (path.tag != ZZ_STR || !path.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.hijack: path must be a string"));
    }
    if (handler.tag != ZZ_FUNC && handler.tag != ZZ_NATIVE) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.hijack: handler must be a function"));
    }
    if (g_http_hijack_count >= HTTP_MAX_HIJACK_ROUTES) return zz_int(0);
    http_hijack_entry *e = &g_http_hijack_table[g_http_hijack_count++];
    e->pattern = zz_strndup(zz_str_cptr(path.s), path.s->len);
    e->plen = strlen(e->pattern);
    e->handler = zz_clone(handler);
    return zz_int(0);
}

// ---- shared request/response helpers ----

// Forward declarations (http_response_new precedes the parse helpers).
static zz_value http_json_field(zz_str *body);

// Response object constructor shared by respond/test paths.
// `body` is shared (retained under both "body" and "text", same as the
// client builder); `headers` is retained.
static zz_value http_response_new(long status, zz_str *body, zz_value headers) {
    zz_value names[5];
    names[0] = zz_str_static("status");
    names[1] = zz_str_static("body");
    names[2] = zz_str_static("headers");
    names[3] = zz_str_static("text");
    names[4] = zz_str_static("json");
    zz_value resp = zz_object_new("http.response", names, 5);
    zz_object_set_field(&resp, "status", (zz_value){ZZ_INT, {.i = (long long)status}});
    zz_object_set_field(&resp, "body", (zz_value){ZZ_STR, {.s = body}});
    zz_object_set_field(&resp, "text", (zz_value){ZZ_STR, {.s = body}});
    zz_object_set_field(&resp, "headers", zz_clone(headers));
    zz_object_set_field(&resp, "json", http_json_field(body));
    return resp;
}

// "field" sub-value of a dict (unit when absent/non-dict). Returns an
// OWNED clone (zz_object_get_field retains) — callers must release.
static zz_value http_dict_field(zz_value dict, const char *field) {
    if (dict.tag != ZZ_DICT || !dict.dict) return zz_unit();
    return zz_object_get_field(&dict, field);
}

// Find a str entry by exact key; returns 1 + sets *out (borrowed).
static int http_dict_find_str(zz_value dict, const char *key, zz_value *out) {
    if (dict.tag != ZZ_DICT || !dict.dict) return 0;
    size_t n = dict.dict->len;
    for (size_t i = 0; i < n; i++) {
        zz_str *k = zz_dict_key_str(&dict.dict->entries[i]);
        zz_value v = dict.dict->entries[i].val;
        if (k && v.tag == ZZ_STR && v.s
            && strlen(key) == k->len && memcmp(key, zz_str_cptr(k), k->len) == 0) {
            *out = v;
            return 1;
        }
    }
    return 0;
}

// Case-insensitive key lookup over a dict; any value type (mirrors the VM
// header fallback, which returns the value as-is). Returns 1 + *out.
static int http_dict_find_ci(zz_value dict, const char *key, zz_value *out) {
    if (dict.tag != ZZ_DICT || !dict.dict) return 0;
    size_t n = dict.dict->len;
    for (size_t i = 0; i < n; i++) {
        zz_str *k = zz_dict_key_str(&dict.dict->entries[i]);
        if (k && strlen(key) == k->len
            && zz_strcasecmp(key, zz_str_cptr(k)) == 0) {
            *out = dict.dict->entries[i].val;
            return 1;
        }
    }
    return 0;
}

// Split "a=1&b=&c" into a str->str dict. No percent-decoding and no pair
// filtering — mirrors the VM's parse_query_string exactly (every &-piece
// yields a pair; missing '=' means empty value).
static zz_value http_parse_query(const char *qs, size_t len) {
    zz_value d = zz_dict_new();
    if (len == 0) return d;
    size_t start = 0;
    for (size_t i = 0; i <= len; i++) {
        if (i == len || qs[i] == '&') {
            size_t piece_len = i - start;
            const char *eq = memchr(qs + start, '=', piece_len);
            size_t klen, vlen;
            const char *vstart;
            if (eq) {
                klen = (size_t)(eq - (qs + start));
                vstart = eq + 1;
                vlen = piece_len - klen - 1;
            } else {
                klen = piece_len;
                vstart = qs + start + piece_len;
                vlen = 0;
            }
            zz_str *k = str_alloc(klen);
            memcpy(zz_str_ptr(k), qs + start, klen);
            zz_str_ptr(k)[klen] = '\0';
            k->len = klen;
            zz_str *v = str_alloc(vlen);
            memcpy(zz_str_ptr(v), vstart, vlen);
            zz_str_ptr(v)[vlen] = '\0';
            v->len = vlen;
            zz_dict_set(d.dict, (zz_value){ZZ_STR, {.s = k}}, (zz_value){ZZ_STR, {.s = v}});
            start = i + 1;
        }
    }
    return d;
}

// Match "/users/:id" against "/users/42" (length-aware, no copying).
// Mirrors the VM's match_pattern: `:x` captures one segment, `:x...`
// (last segment only) captures the greedy tail joined by `/` (possibly
// empty, so `/files` matches `/files/:path...` with `path=""`), `*`
// matches one segment. Whole-pattern `*` is handled by the caller's
// catch-all loop; arity must otherwise match exactly.
static int http_match_pattern(const char *pat, size_t patlen, const char *path, size_t pathlen,
                              zz_value params) {
    while (patlen > 0 && pat[0] == '/') { pat++; patlen--; }
    while (patlen > 0 && pat[patlen - 1] == '/') patlen--;
    while (pathlen > 0 && path[0] == '/') { path++; pathlen--; }
    while (pathlen > 0 && path[pathlen - 1] == '/') pathlen--;
    // Segment counts (Rust "".split('/') yields one empty segment).
    size_t pn = 1, an = 1;
    for (size_t i = 0; i < patlen; i++) if (pat[i] == '/') pn++;
    for (size_t i = 0; i < pathlen; i++) if (path[i] == '/') an++;
    // Empty pattern ("/") matches only empty path.
    if (patlen == 0) return pathlen == 0;
    // Detect a greedy `:name...` tail (last pattern segment only).
    size_t last_slash = 0;
    int has_slash = 0;
    for (size_t i = 0; i < patlen; i++) if (pat[i] == '/') { last_slash = i; has_slash = 1; }
    const char *last_seg = has_slash ? pat + last_slash + 1 : pat;
    size_t last_len = has_slash ? patlen - last_slash - 1 : patlen;
    int is_wild = (last_len > 4 && last_seg[0] == ':' &&
                   last_len - 1 >= 3 &&
                   memcmp(last_seg + last_len - 3, "...", 3) == 0 &&
                   last_len - 4 >= 1);
    size_t prefix_segs = has_slash ? pn - 1 : 0;
    if (is_wild) {
        // Malformed tails (`:`, `:...`, bad name) never match (VM: None).
        size_t nm_len = last_len - 4;
        if (nm_len == 0) return 0;
        char fc = last_seg[1];
        if (!((fc >= 'A' && fc <= 'Z') || (fc >= 'a' && fc <= 'z') || fc == '_')) return 0;
        for (size_t i = 1; i < 1 + nm_len; i++) {
            char c = last_seg[i];
            if (!((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') ||
                  (c >= '0' && c <= '9') || c == '_')) return 0;
        }
        if (an < prefix_segs) return 0;
        // Match the literal/param prefix, then capture the tail.
        size_t pi = 0, ai = 0;
        for (size_t s = 0; s < prefix_segs; s++) {
            size_t pj = pi, aj = ai;
            while (pj < patlen && pat[pj] != '/') pj++;
            while (aj < pathlen && path[aj] != '/') aj++;
            size_t plen = pj - pi, alen = aj - ai;
            if (plen > 0 && pat[pi] == ':') {
                zz_str *k = str_alloc(plen - 1);
                memcpy(zz_str_ptr(k), pat + pi + 1, plen - 1);
                zz_str_ptr(k)[plen - 1] = '\0';
                k->len = plen - 1;
                zz_str *v = str_alloc(alen);
                memcpy(zz_str_ptr(v), path + ai, alen);
                zz_str_ptr(v)[alen] = '\0';
                v->len = alen;
                zz_dict_set(params.dict, (zz_value){ZZ_STR, {.s = k}}, (zz_value){ZZ_STR, {.s = v}});
            } else if (!((plen == alen && memcmp(pat + pi, path + ai, plen) == 0)
                         || (plen == 1 && pat[pi] == '*'))) {
                return 0;
            }
            pi = pj + 1;
            ai = aj + 1;
        }
        // Tail = remainder of the path (possibly empty).
        const char *tstart;
        size_t tlen;
        if (ai >= pathlen) {
            // Path == prefix exactly (`/files`): empty tail.
            tstart = path + pathlen;
            tlen = 0;
        } else if (path[ai] == '/') {
            tstart = path + ai + 1;
            tlen = pathlen - ai - 1;
        } else {
            tstart = path + ai;
            tlen = pathlen - ai;
        }
        zz_str *k = str_alloc(nm_len);
        memcpy(zz_str_ptr(k), last_seg + 1, nm_len);
        zz_str_ptr(k)[nm_len] = '\0';
        k->len = nm_len;
        zz_str *v = str_alloc(tlen);
        if (tlen) memcpy(zz_str_ptr(v), tstart, tlen);
        zz_str_ptr(v)[tlen] = '\0';
        v->len = tlen;
        zz_dict_set(params.dict, (zz_value){ZZ_STR, {.s = k}}, (zz_value){ZZ_STR, {.s = v}});
        return 1;
    }
    if (pn != an) return 0;
    size_t pi = 0, ai = 0;
    for (size_t s = 0; s < pn; s++) {
        size_t pj = pi, aj = ai;
        while (pj < patlen && pat[pj] != '/') pj++;
        while (aj < pathlen && path[aj] != '/') aj++;
        size_t plen = pj - pi, alen = aj - ai;
        if (plen > 0 && pat[pi] == ':') {
            zz_str *k = str_alloc(plen - 1);
            memcpy(zz_str_ptr(k), pat + pi + 1, plen - 1);
            zz_str_ptr(k)[plen - 1] = '\0';
            k->len = plen - 1;
            zz_str *v = str_alloc(alen);
            memcpy(zz_str_ptr(v), path + ai, alen);
            zz_str_ptr(v)[alen] = '\0';
            v->len = alen;
            zz_dict_set(params.dict, (zz_value){ZZ_STR, {.s = k}}, (zz_value){ZZ_STR, {.s = v}});
        } else if (!((plen == alen && memcmp(pat + pi, path + ai, plen) == 0)
                     || (plen == 1 && pat[pi] == '*'))) {
            return 0;
        }
        pi = pj + 1;
        ai = aj + 1;
    }
    return 1;
}

// Build an .err(str) variant with a formatted message.
static zz_value http_errf(const char *fmt, const char *arg) {
    char buf[512];
    snprintf(buf, sizeof buf, fmt, arg);
    size_t n = strlen(buf);
    return zz_variant_err(zz_str_new(buf, n));
}

// Move the inner value out of a Result/Option variant: drops the box and
// transfers ownership of the inner's references to the caller (a shared
// box yields a clone instead — see `zz_vbox_take`).
static zz_value http_variant_take(zz_value r) {
    return zz_vbox_take(r.payload);
}

// Parse a body string the way the VM's response/body json accessors do:
// always a Result — `.ok(json)` on success (so `res.json()?` works),
// `.err("JSON parse error")` otherwise. (zz_json_parse itself returns a
// wrapped Result; the payload is taken out and re-wrapped to keep one
// uniform shape.)
static zz_value http_parse_body_json(zz_value body) {
    zz_str *s = (body.tag == ZZ_STR && body.s) ? body.s : NULL;
    // Mirror the VM: an empty/missing body fails parsing like any
    // invalid JSON (extract_dict_field_str yields "" for missing).
    zz_value bs = s ? (zz_value){ZZ_STR, {.s = s}} : zz_str_static("");
    int jerr = 0;
    zz_value r = zz_json_parse(bs, &jerr);
    if (r.tag == ZZ_RESULT_OK && r.payload) {
        // Always a Result (like the VM): take the payload out (frees the
        // parse wrapper; ownership transfers) and re-wrap as .ok so
        // `res.json()?` works on both engines. No release: take consumed it.
        zz_value inner = http_variant_take(r);
        return zz_variant_ok(inner);
    }
    zz_release(&r);
    return zz_variant_err(zz_str_static("JSON parse error"));
}

// Stored "json" field for a fresh response object: bare json on success,
// unit when the body isn't valid JSON (the .json() METHOD re-parses and
// yields .err there — see zz_http_response_json).
static zz_value http_json_field(zz_str *body) {
    if (!body || body->len == 0) return zz_unit();
    int jerr = 0;
    zz_value r = zz_json_parse((zz_value){ZZ_STR, {.s = body}}, &jerr);
    if (r.tag == ZZ_RESULT_OK && r.payload) {
        return http_variant_take(r);
    }
    zz_release(&r);
    return zz_unit();
}

// zz_http_respond(status, body, headers) → HttpResponse object.
// Mirrors the VM: int status 100-599, str body, str->str headers dict
// (non-str pairs dropped). Arg violations raise (*err=1).
zz_value zz_http_respond(zz_value status, zz_value body, zz_value headers, int *err) {
    if (status.tag != ZZ_INT || status.i < 100 || status.i > 599) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.respond: status out of range (100-599)"));
    }
    if (body.tag != ZZ_STR || !body.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.respond: body must be a string"));
    }
    if (headers.tag != ZZ_DICT || !headers.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.respond: headers must be a dict"));
    }
    *err = 0;
    zz_value hdrs = zz_dict_new();
    size_t n = headers.dict->len;
    for (size_t i = 0; i < n; i++) {
        zz_str *k = zz_dict_key_str(&headers.dict->entries[i]);
        zz_value v = headers.dict->entries[i].val;
        if (k && v.tag == ZZ_STR && v.s) {
            zz_dict_set(hdrs.dict, (zz_value){ZZ_STR, {.s = k}}, zz_clone(v));
        }
    }
    zz_value resp = http_response_new((long)status.i, body.s, hdrs);
    zz_release(&hdrs);
    return resp;
}

// zz_http_param(req, name) → .ok(str) | .err("param `x` not found").
zz_value zz_http_param(zz_value req, zz_value name, int *err) {
    if (req.tag != ZZ_DICT || !req.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.param: expected a dict"));
    }
    if (name.tag != ZZ_STR || !name.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.param: expected a str name"));
    }
    *err = 0;
    zz_value params = http_dict_field(req, "params");
    zz_value out;
    int found = http_dict_find_str(params, zz_str_cptr(name.s), &out);
    zz_value ret = found ? zz_variant_ok(zz_clone(out))
                         : http_errf("param `%s` not found", zz_str_cptr(name.s));
    zz_release(&params);
    return ret;
}

// zz_http_query(req) → query dict (empty when absent — mirrors the VM).
zz_value zz_http_query(zz_value req, int *err) {
    if (req.tag != ZZ_DICT || !req.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.query: expected a dict"));
    }
    *err = 0;
    zz_value q = http_dict_field(req, "query");
    zz_value ret = (q.tag == ZZ_DICT && q.dict) ? zz_clone(q) : zz_dict_new();
    zz_release(&q);
    return ret;
}

// zz_http_header(req, name) → .ok(value) | .err("header `x` not found").
// Nested "headers" dict first (case-insensitive), then a top-level
// case-insensitive scan — mirrors the VM fallback exactly.
zz_value zz_http_header(zz_value req, zz_value name, int *err) {
    if (req.tag != ZZ_DICT || !req.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.header: expected a dict"));
    }
    if (name.tag != ZZ_STR || !name.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.header: expected a str name"));
    }
    *err = 0;
    const char *nname = zz_str_cptr(name.s);
    zz_value hdrs = http_dict_field(req, "headers");
    zz_value out;
    zz_value ret;
    if (http_dict_find_ci(hdrs, nname, &out)) {
        ret = zz_variant_ok(zz_clone(out));
    } else if (http_dict_find_ci(req, nname, &out)) {
        ret = zz_variant_ok(zz_clone(out));
    } else {
        ret = http_errf("header `%s` not found", nname);
    }
    zz_release(&hdrs);
    return ret;
}

// zz_http_body_json(req) → parsed JSON, or .err on parse failure.
// Missing/non-str body behaves as "" (mirrors extract_dict_field_str).
zz_value zz_http_body_json(zz_value req, int *err) {
    if (req.tag != ZZ_DICT || !req.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.body_json: expected a dict"));
    }
    *err = 0;
    zz_value b = http_dict_field(req, "body");
    zz_value ret = http_parse_body_json(b);
    zz_release(&b);
    return ret;
}

// zz_http_body_form(req) → form-decoded dict of the body string.
zz_value zz_http_body_form(zz_value req, int *err) {
    if (req.tag != ZZ_DICT || !req.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.body_form: expected a dict"));
    }
    *err = 0;
    zz_value b = http_dict_field(req, "body");
    zz_value ret = zz_dict_new();
    if (b.tag == ZZ_STR && b.s) {
        zz_release(&ret);
        ret = http_parse_query(zz_str_cptr(b.s), b.s->len);
    }
    zz_release(&b);
    return ret;
}

// zz_http_body_bytes(req) → exact raw request body bytes.
// Unlike body_json/body_form (text), binary uploads round-trip intact.
// Mirrors the VM's `http.body_bytes`.
zz_value zz_http_body_bytes(zz_value req, int *err) {
    *err = 0;
    if (req.tag != ZZ_DICT || !req.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.body_bytes: expected a dict"));
    }
    zz_value b = http_dict_field(req, "body");
    zz_value out;
    if (b.tag == ZZ_STR && b.s) {
        // Raw bytes must be a real zz_bytes (the str layout is different:
        // tagging a zz_str as ZZ_BYTES makes `b[i]` read `buf` out of a
        // length field → SIGSEGV). Missing/non-str body → empty, like the VM.
        out = zz_bytes_new((const unsigned char *)zz_str_cptr(b.s), b.s->len);
    } else {
        out = zz_bytes_new(NULL, 0);
    }
    zz_release(&b);
    return out;
}

// ---- in-process dispatch (http.test / http.handle) ----

// Find the best route for (method, path): exact string equality
// short-circuits (VM `best_match`), otherwise the highest
// `(literals, params, -wildcards)` score wins, first-registered breaking
// ties; whole-pattern `"*"` is the last-resort catch-all. Mirrors the VM's
// find order. Fills params (possibly empty). Returns handler or unit when
// none matched.
// Pattern attempts fill a scratch dict merged only on success — a failed
// attempt must not leak partial captures into a later route's params
// (the VM discards its per-route vec the same way).
static http_route_entry *http_match_entry(const char *method, const char *path, size_t pathlen,
                                          zz_value params) {
    // Pass 1: exact string equality short-circuits scoring entirely.
    for (int i = 0; i < g_http_route_count; i++) {
        http_route_entry *e = &g_http_route_table[i];
        if (strcmp(e->method, method) != 0) continue;
        if (strcmp(e->pattern, "*") == 0) continue;
        if (e->plen == pathlen && memcmp(e->pattern, path, pathlen) == 0) return e;
    }
    // Pass 2: scored patterns (skip exact hits above and "*" catch-alls).
    http_route_entry *best = NULL;
    long best_lit = -1, best_param = -1, best_wild = 1;
    zz_value best_params = zz_dict_new();
    for (int i = 0; i < g_http_route_count; i++) {
        http_route_entry *e = &g_http_route_table[i];
        if (strcmp(e->method, method) != 0) continue;
        size_t plen = e->plen;
        if (strcmp(e->pattern, "*") == 0) continue;
        if (plen == pathlen && memcmp(e->pattern, path, pathlen) == 0) continue;
        zz_value scratch = zz_dict_new();
        int hit = http_match_pattern(e->pattern, plen, path, pathlen, scratch);
        if (hit) {
            // Score from the pattern text: literals > params > wildcards.
            long lit = 0, par = 0, wild = 0;
            const char *p = e->pattern;
            size_t n = plen;
            while (n > 0 && *p == '/') { p++; n--; }
            while (n > 0 && p[n - 1] == '/') n--;
            size_t seg = 0, segs = 1;
            for (size_t k = 0; k < n; k++) if (p[k] == '/') segs++;
            for (size_t s = 0; s < segs; s++) {
                size_t j = seg;
                while (j < n && p[j] != '/') j++;
                size_t sl = j - seg;
                if (sl > 0 && p[seg] == ':') {
                    if (sl >= 4 && memcmp(p + j - 3, "...", 3) == 0) wild++;
                    else par++;
                } else if (!(sl == 1 && p[seg] == '*')) {
                    lit++;
                } else {
                    wild++;
                }
                seg = j + 1;
            }
            // Higher literals, then higher params, then fewer wildcards;
            // first-registered wins ties (strict > keeps the incumbent).
            int better = 0;
            if (!best) better = 1;
            else if (lit != best_lit) better = (lit > best_lit);
            else if (par != best_param) better = (par > best_param);
            else if (wild != best_wild) better = (wild < best_wild);
            if (better) {
                best = e;
                best_lit = lit;
                best_param = par;
                best_wild = wild;
                zz_release(&best_params);
                best_params = scratch;
            } else {
                zz_release(&scratch);
            }
        } else {
            zz_release(&scratch);
        }
    }
    if (best) {
        for (size_t k = 0; k < best_params.dict->len; k++) {
            zz_str *ek = zz_dict_key_str(&best_params.dict->entries[k]);
            if (!ek) continue; // typed {str: _} params; skip anything else
            zz_value ev = best_params.dict->entries[k].val;
            zz_dict_set(params.dict, (zz_value){ZZ_STR, {.s = ek}}, zz_clone(ev));
        }
        zz_release(&best_params);
        return best;
    }
    zz_release(&best_params);
    for (int i = 0; i < g_http_route_count; i++) {
        http_route_entry *e = &g_http_route_table[i];
        if (strcmp(e->method, method) == 0 && strcmp(e->pattern, "*") == 0) return e;
    }
    return NULL;
}

// Exact-only match without any allocation: used by the socket fast path
// probe so exact routes (the common case) never touch the heap. Returns
// NULL when no exact hit (caller falls back to the full matcher for
// :param patterns and "*").
static http_route_entry *http_match_exact(const char *method, const char *path, size_t pathlen) {
    for (int i = 0; i < g_http_route_count; i++) {
        http_route_entry *e = &g_http_route_table[i];
        if (e->has_param) continue;
        if (strcmp(e->method, method) != 0) continue;
        if (e->plen == pathlen && memcmp(e->pattern, path, pathlen) == 0) return e;
    }
    return NULL;
}

static zz_value http_match_route(const char *method, const char *path, size_t pathlen,
                                 zz_value params) {
    http_route_entry *e = http_match_entry(method, path, pathlen, params);
    return e ? e->handler : zz_unit();
}

// Build the request dict the VM dispatcher builds: method/path/body
// strings, headers, parsed query, matched params. `headers` is moved
// (adopted into the dict).
static zz_value http_test_request(const char *method, const char *path, size_t pathlen,
                                  zz_value body, zz_value headers, zz_value query, zz_value params) {
    zz_value req = zz_dict_new();
    zz_dict_set(req.dict, zz_str_static("method"), zz_str_new(method, strlen(method)));
    zz_dict_set(req.dict, zz_str_static("path"), zz_str_new(path, pathlen));
    zz_dict_set(req.dict, zz_str_static("body"), zz_clone(body));
    zz_dict_set(req.dict, zz_str_static("headers"), headers);
    zz_dict_set(req.dict, zz_str_static("query"), query);
    zz_dict_set(req.dict, zz_str_static("params"), params);
    return req;
}

// 500 response object with a text message (dispatch-level failures, which
// the VM wraps into a 500 Response rather than raising).
static zz_value http_500(const char *msg, size_t len) {
    zz_str *b = str_alloc(len);
    memcpy(zz_str_ptr(b), msg, len);
    zz_str_ptr(b)[len] = '\0';
    b->len = len;
    zz_value hdrs = zz_dict_new();
    zz_value r = http_response_new(500, b, hdrs);
    zz_release(&hdrs);
    zz_value owned = {ZZ_STR, {.s = b}};
    zz_release(&owned);
    return r;
}

// Wrap a handler return the way the VM dispatcher does: str → 200 text,
// response object → passthrough, other scalars → 200 Display (unit
// renders empty, exactly like the VM), containers → 500 (the VM
// serializes dict/array to JSON here; no value→JSON helper exists in
// the C runtime yet — Step-2 remainder, now socket-visible too).
// Fresh {"Content-Type": "text/plain; charset=utf-8"} dict (the VM's
// default for str/scalar handler results).
static zz_value http_text_plain_hdrs(void) {
    static const char ct_text[] = "text/plain; charset=utf-8";
    zz_value hdrs = zz_dict_new();
    zz_str *ct = str_alloc(sizeof(ct_text) - 1);
    memcpy(zz_str_ptr(ct), ct_text, sizeof(ct_text) - 1);
    zz_str_ptr(ct)[sizeof(ct_text) - 1] = '\0';
    ct->len = sizeof(ct_text) - 1;
    zz_dict_set(hdrs.dict, zz_str_static("Content-Type"), (zz_value){ZZ_STR, {.s = ct}});
    return hdrs;
}

static zz_value http_wrap_result(zz_value r) {
    if (r.tag == ZZ_STR && r.s) {
        zz_value hdrs = http_text_plain_hdrs();
        zz_str *b = str_alloc(r.s->len);
        memcpy(zz_str_ptr(b), zz_str_cptr(r.s), r.s->len);
        zz_str_ptr(b)[r.s->len] = '\0';
        b->len = r.s->len;
        zz_value resp = http_response_new(200, b, hdrs);
        zz_release(&hdrs);
        // http_response_new retains the body under both fields; drop the
        // fresh allocation's own ref so the object owns exactly two.
        zz_value owned = {ZZ_STR, {.s = b}};
        zz_release(&owned);
        return resp;
    }
    if (r.tag == ZZ_OBJECT) {
        zz_value st = zz_object_get_field(&r, "status");
        int is_resp = (st.tag == ZZ_INT);
        zz_release(&st);
        if (is_resp) return zz_clone(r);
    }
    if (r.tag != ZZ_ARRAY && r.tag != ZZ_DICT && r.tag != ZZ_JSON) {
        // Other scalars (int/float/bool/unit/...) → 200 Display, exactly
        // like the VM's `format!("{other}")` fallback.
        char *disp = zz_value_to_string(&r);
        size_t dl = strlen(disp);
        zz_str *b = str_alloc(dl);
        memcpy(zz_str_ptr(b), disp, dl);
        zz_str_ptr(b)[dl] = '\0';
        b->len = dl;
        free(disp);
        zz_value hdrs = http_text_plain_hdrs();
        zz_value resp = http_response_new(200, b, hdrs);
        zz_release(&hdrs);
        zz_value owned = {ZZ_STR, {.s = b}};
        zz_release(&owned);
        return resp;
    }
    const char *msg = "http.test: unsupported handler return type (Step-2: dict/array JSON)";
    return http_500(msg, strlen(msg));
}

// True when `path` matches a route registered for a different method
// (whole-pattern `*` never counts — it matches everything by design,
// so counting it would turn every miss into a 405). Mirrors the VM's
// `matches_other_method`.
static int http_matches_other_method(const char *method, const char *path, size_t pathlen) {
    for (int i = 0; i < g_http_route_count; i++) {
        http_route_entry *e = &g_http_route_table[i];
        if (strcmp(e->method, method) == 0) continue;
        if (strcmp(e->pattern, "*") == 0) continue;
        if (e->plen == pathlen && memcmp(e->pattern, path, pathlen) == 0) return 1;
        zz_value scratch = zz_dict_new();
        int hit = http_match_pattern(e->pattern, e->plen, path, pathlen, scratch);
        zz_release(&scratch);
        if (hit) return 1;
    }
    return 0;
}

// Comma-joined methods whose routes match `path` (for 405 `Allow`),
// registration order, deduped. Mirrors the VM's `allowed_methods`
// (whole-pattern `*` counts here — it does match the path).
static void http_allowed_methods(const char *path, size_t pathlen, char *out, size_t cap) {
    out[0] = '\0';
    size_t len = 0;
    const char *seen[16];
    size_t nseen = 0;
    for (int i = 0; i < g_http_route_count; i++) {
        http_route_entry *e = &g_http_route_table[i];
        int dup = 0;
        for (size_t k = 0; k < nseen; k++) {
            if (strcmp(seen[k], e->method) == 0) { dup = 1; break; }
        }
        if (dup) continue;
        int hit;
        if (strcmp(e->pattern, "*") == 0) {
            hit = 1;
        } else if (e->plen == pathlen && memcmp(e->pattern, path, pathlen) == 0) {
            hit = 1;
        } else {
            zz_value scratch = zz_dict_new();
            hit = http_match_pattern(e->pattern, e->plen, path, pathlen, scratch);
            zz_release(&scratch);
        }
        if (hit && nseen < 16) {
            seen[nseen++] = e->method;
            size_t ml = strlen(e->method);
            if (len + (len ? 2 : 0) + ml + 1 <= cap) {
                if (len) { out[len++] = ','; out[len++] = ' '; }
                memcpy(out + len, e->method, ml);
                len += ml;
                out[len] = '\0';
            }
        }
    }
}

// 405 response object with an `Allow` header (path exists under another
// method — a normal response like the VM's, NOT a dispatch failure).
static zz_value http_405(const char *allow) {
    static const char body[] = "Method Not Allowed";
    zz_str *b = str_alloc(sizeof(body) - 1);
    memcpy(zz_str_ptr(b), body, sizeof(body) - 1);
    zz_str_ptr(b)[sizeof(body) - 1] = '\0';
    b->len = sizeof(body) - 1;
    zz_value hdrs = zz_dict_new();
    if (allow && *allow) {
        size_t al = strlen(allow);
        zz_str *av = str_alloc(al);
        memcpy(zz_str_ptr(av), allow, al);
        zz_str_ptr(av)[al] = '\0';
        av->len = al;
        zz_dict_set(hdrs.dict, zz_str_static("Allow"), (zz_value){ZZ_STR, {.s = av}});
    }
    zz_value r = http_response_new(405, b, hdrs);
    zz_release(&hdrs);
    zz_value owned = {ZZ_STR, {.s = b}};
    zz_release(&owned);
    return r;
}

// 429 response for a tripped rate limiter. Mirrors the VM's
// dispatch_with_request short-circuit: plain-text body + Retry-After.
static zz_value http_rate_limited(uint64_t retry_after) {
    static const char msg[] = "Too Many Requests";
    zz_str *b = str_alloc(sizeof msg - 1);
    memcpy(zz_str_ptr(b), msg, sizeof msg - 1);
    zz_str_ptr(b)[sizeof msg - 1] = '\0';
    b->len = sizeof msg - 1;
    zz_value hdrs = zz_dict_new();
    zz_value ct = zz_str_new("text/plain; charset=utf-8", 25);
    zz_dict_set(hdrs.dict, zz_str_static("Content-Type"), ct);
    char retry_buf[32];
    int retry_len = snprintf(retry_buf, sizeof retry_buf, "%llu",
                             (unsigned long long)retry_after);
    if (retry_len > 0) {
        zz_value ra = zz_str_new(retry_buf, (size_t)retry_len);
        zz_dict_set(hdrs.dict, zz_str_static("Retry-After"), ra);
    }
    zz_value resp = http_response_new(429, b, hdrs);
    zz_release(&hdrs);
    zz_value owned = {ZZ_STR, {.s = b}};
    zz_release(&owned);
    return resp;
}

// ---- static file serving (mirrors stdlib http/static_files.rs) ----

// Forward declarations: the fs helpers live further down (same TU).
static long long zz_fs_mtime_ns(const struct stat *st);
static int zz_fs_is_regular(const struct stat *st);

static int http_hex_digit(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

// Percent-decode like `urlencoding::decode`: `+` stays literal, and any
// malformed escape (`%zz`, a truncated `%4`) makes the whole decode fail
// (returns NULL) so the caller can fall back to the raw path, exactly like
// the VM's `unwrap_or_else(|_| rel.to_string())`.
static char *http_pct_decode(const char *s, size_t n, size_t *out_len) {
    char *out = (char *)malloc(n + 1);
    if (!out) return NULL;
    size_t w = 0;
    for (size_t i = 0; i < n; i++) {
        if (s[i] == '%') {
            if (i + 2 >= n) {
                free(out);
                return NULL;
            }
            int hi = http_hex_digit(s[i + 1]);
            int lo = http_hex_digit(s[i + 2]);
            if (hi < 0 || lo < 0) {
                free(out);
                return NULL;
            }
            out[w++] = (char)((hi << 4) | lo);
            i += 2;
            continue;
        }
        out[w++] = s[i];
    }
    out[w] = '\0';
    *out_len = w;
    return out;
}

// Lexical Unix normalize (mirror of `fs.path.normalize(_, Style::Unix)`):
// redundant separators collapse, `.` segments drop, `..` pops the previous
// segment (never cancels another `..`), `""` becomes ".".
static char *http_norm_path(const char *s, size_t n, size_t *out_len) {
    char *out = (char *)malloc(n + 2);
    if (!out) return NULL;
    size_t w = 0;
    size_t i = 0;
    for (;;) {
        size_t start = i;
        while (i < n && s[i] != '/') i++;
        size_t seg_len = i - start;
        const char *seg = s + start;
        if (seg_len == 0 || (seg_len == 1 && seg[0] == '.')) {
            // skip
        } else if (seg_len == 2 && seg[0] == '.' && seg[1] == '.') {
            size_t p = w;
            while (p > 0 && out[p - 1] != '/') p--;
            size_t prev_len = w - p;
            if (prev_len > 0 && !(prev_len == 2 && out[p] == '.' && out[p + 1] == '.')) {
                w = p;
                if (w > 0) w--; // drop the separator before the popped segment
            } else {
                if (w > 0) out[w++] = '/';
                out[w++] = '.';
                out[w++] = '.';
            }
        } else {
            if (w > 0) out[w++] = '/';
            memcpy(out + w, seg, seg_len);
            w += seg_len;
        }
        if (i >= n) break;
        i++; // skip '/'
    }
    if (w == 0) out[w++] = '.';
    out[w] = '\0';
    *out_len = w;
    return out;
}

// Canonical absolute path (VM: std::fs::canonicalize). NULL when the path
// does not exist. POSIX resolves symlinks; Windows normalizes only.
static char *http_canon_path(const char *p) {
#ifdef ZZ_OS_WINDOWS
    return _fullpath(NULL, p, 0);
#else
    return realpath(p, NULL);
#endif
}

// 64-bit absolute seek (Range serving must not truncate past 2 GB on
// LLP64 Windows, where `long` is 32-bit).
static int http_fseek_set(FILE *f, long long off) {
#ifdef ZZ_OS_WINDOWS
    return _fseeki64(f, off, SEEK_SET);
#else
    return fseeko(f, (off_t)off, SEEK_SET);
#endif
}

static int http_is_dir(const struct stat *st) {
#ifdef ZZ_OS_WINDOWS
    return (st->st_mode & _S_IFMT) == _S_IFDIR;
#else
    return S_ISDIR(st->st_mode);
#endif
}

// Canonical paths use the host separator (`realpath`/`_fullpath` both
// normalize to it), so `\` counts as one on Windows only.
static int http_is_path_sep(char c) {
#ifdef ZZ_OS_WINDOWS
    return c == '/' || c == '\\';
#else
    return c == '/';
#endif
}

// `guess_mime` from static_files.rs (lowercase extension match).
static const char *http_static_mime(const char *path) {
    // Extension of the final path segment only (`/a.b/file` has none).
    const char *base = path;
    for (const char *p = path; *p; p++) {
        if (http_is_path_sep(*p)) base = p + 1;
    }
    const char *dot = strrchr(base, '.');
    if (!dot) return "application/octet-stream";
    const char *ext = dot + 1;
    if (zz_strcasecmp(ext, "html") == 0 || zz_strcasecmp(ext, "htm") == 0) return "text/html; charset=utf-8";
    if (zz_strcasecmp(ext, "css") == 0) return "text/css; charset=utf-8";
    if (zz_strcasecmp(ext, "mjs") == 0 || zz_strcasecmp(ext, "js") == 0) return "application/javascript; charset=utf-8";
    if (zz_strcasecmp(ext, "json") == 0 || zz_strcasecmp(ext, "map") == 0) return "application/json";
    if (zz_strcasecmp(ext, "wasm") == 0) return "application/wasm";
    if (zz_strcasecmp(ext, "xml") == 0) return "application/xml";
    if (zz_strcasecmp(ext, "csv") == 0) return "text/csv; charset=utf-8";
    if (zz_strcasecmp(ext, "txt") == 0 || zz_strcasecmp(ext, "md") == 0) return "text/plain; charset=utf-8";
    if (zz_strcasecmp(ext, "png") == 0) return "image/png";
    if (zz_strcasecmp(ext, "jpg") == 0 || zz_strcasecmp(ext, "jpeg") == 0) return "image/jpeg";
    if (zz_strcasecmp(ext, "gif") == 0) return "image/gif";
    if (zz_strcasecmp(ext, "svg") == 0) return "image/svg+xml";
    if (zz_strcasecmp(ext, "webp") == 0) return "image/webp";
    if (zz_strcasecmp(ext, "avif") == 0) return "image/avif";
    if (zz_strcasecmp(ext, "ico") == 0) return "image/x-icon";
    if (zz_strcasecmp(ext, "mp4") == 0) return "video/mp4";
    if (zz_strcasecmp(ext, "webm") == 0) return "video/webm";
    if (zz_strcasecmp(ext, "mp3") == 0) return "audio/mpeg";
    if (zz_strcasecmp(ext, "woff") == 0) return "font/woff";
    if (zz_strcasecmp(ext, "woff2") == 0) return "font/woff2";
    if (zz_strcasecmp(ext, "otf") == 0) return "font/otf";
    if (zz_strcasecmp(ext, "ttf") == 0) return "font/ttf";
    return "application/octet-stream";
}

// Plain-text response used by the static handler (VM text bodies).
static zz_value http_static_plain(long status, const char *body, const char *content_range) {
    size_t blen = strlen(body);
    zz_str *b = str_alloc(blen);
    memcpy(zz_str_ptr(b), body, blen);
    zz_str_ptr(b)[blen] = '\0';
    b->len = blen;
    zz_value hdrs = zz_dict_new();
    zz_value ct = zz_str_new("text/plain; charset=utf-8", 25);
    zz_dict_set(hdrs.dict, zz_str_static("Content-Type"), ct);
    if (content_range) {
        zz_value cr = zz_str_new(content_range, strlen(content_range));
        zz_dict_set(hdrs.dict, zz_str_static("Content-Range"), cr);
    }
    zz_value resp = http_response_new(status, b, hdrs);
    zz_release(&hdrs);
    zz_value owned = {ZZ_STR, {.s = b}};
    zz_release(&owned);
    return resp;
}

static const char *http_header_str(zz_value headers, const char *name) {
    zz_value v;
    if (!http_dict_find_ci(headers, name, &v)) return NULL;
    if (v.tag != ZZ_STR || !v.s) return NULL;
    return zz_str_cptr(v.s);
}

// `If-None-Match` hit: `*` or our ETag listed (weak prefix tolerated).
static int http_none_match(zz_value headers, const char *etag) {
    const char *inm = http_header_str(headers, "if-none-match");
    if (!inm) return 0;
    size_t elen = strlen(etag);
    const char *p = inm;
    while (*p) {
        while (*p == ' ' || *p == '\t') p++;
        const char *comma = strchr(p, ',');
        const char *end = comma ? comma : p + strlen(p);
        const char *q = end;
        while (q > p && (q[-1] == ' ' || q[-1] == '\t')) q--;
        if (q - p >= 2 && p[0] == 'W' && p[1] == '/') p += 2;
        size_t tlen = (size_t)(q - p);
        if ((tlen == 1 && p[0] == '*') || (tlen == elen && memcmp(p, etag, elen) == 0)) return 1;
        if (!comma) break;
        p = comma + 1;
    }
    return 0;
}

// Strict unsigned decimal parse over [s, e) (Rust `str::parse::<u64>`:
// digits only, no sign, no trailing garbage; surrounding blanks already
// trimmed by the caller). Returns 0 on failure.
static int http_parse_u64_span(const char *s, const char *e, long long *out) {
    if (s >= e) return 0;
    unsigned long long v = 0;
    for (const char *p = s; p < e; p++) {
        if (*p < '0' || *p > '9') return 0;
        unsigned d = (unsigned)(*p - '0');
        if (v > (ULLONG_MAX - d) / 10ULL) return 0;
        v = v * 10ULL + d;
    }
    *out = v > (unsigned long long)LLONG_MAX ? LLONG_MAX : (long long)v;
    return 1;
}

// Parse a single `Range: bytes=a-b | a- | -n` header.
// Returns -1 when unsatisfiable (416), 0 when absent, 1 with a range.
static int http_parse_range(zz_value headers, long long len,
                            long long *start, long long *end) {
    const char *raw = http_header_str(headers, "range");
    if (!raw) return 0;
    while (*raw == ' ' || *raw == '\t') raw++;
    if (strncmp(raw, "bytes=", 6) != 0) return -1;
    const char *spec = raw + 6;
    while (*spec == ' ' || *spec == '\t') spec++;
    if (strchr(spec, ',')) return -1; // multi-range: 416 (no multipart)
    const char *dash = strchr(spec, '-');
    if (!dash) return -1;
    const char *spec_end = spec + strlen(spec);
    // Trim trailing blanks (Rust `trim()` before parsing each side).
    const char *trim_end = spec_end;
    while (trim_end > spec && (trim_end[-1] == ' ' || trim_end[-1] == '\t')) trim_end--;
    const char *left_end = dash;
    while (left_end > spec && (left_end[-1] == ' ' || left_end[-1] == '\t')) left_end--;
    const char *right = dash + 1;
    while (right < trim_end && (*right == ' ' || *right == '\t')) right++;

    if (left_end == spec) {
        // suffix: last N bytes
        long long n = 0;
        if (!http_parse_u64_span(right, trim_end, &n) || n <= 0 || len == 0) return -1;
        if (n > len) n = len;
        *start = len - n;
        *end = len - 1;
        return 1;
    }
    long long s = 0;
    if (!http_parse_u64_span(spec, left_end, &s) || s >= len) return -1;
    long long en;
    if (right == trim_end) {
        en = len - 1;
    } else {
        if (!http_parse_u64_span(right, trim_end, &en)) return -1;
        if (en > len - 1) en = len - 1;
    }
    if (en < s) return -1;
    *start = s;
    *end = en;
    return 1;
}

// Serve a static file under a registered prefix. Sets *matched when a
// prefix matched (any response — including 403/404 — is then final).
// Mirrors the VM's `serve_dir`/`serve_dir_at`: longest prefix wins and
// `serve_dir` (prefix "/") is a catch-all.
static zz_value http_serve_static_file(const char *path, size_t pathlen,
                                       zz_value headers, int *matched) {
    *matched = 0;
    int best = -1;
    size_t best_plen = 0;
    for (int i = 0; i < g_http_static_dir_count; i++) {
        http_static_dir *d = &g_http_static_dirs[i];
        size_t plen = d->plen;
        int hit;
        if (plen == 1 && d->prefix[0] == '/') {
            hit = 1;
        } else {
            hit = plen <= pathlen && memcmp(d->prefix, path, plen) == 0
                  && (plen == pathlen || path[plen] == '/');
        }
        if (hit && (best < 0 || plen > best_plen)) {
            best = i;
            best_plen = plen;
        }
    }
    if (best < 0) return zz_unit();
    *matched = 1;

    http_static_dir *d = &g_http_static_dirs[best];
    // Sub-path always carries a leading '/', exactly like the VM's
    // strip_static_prefix (root prefix returns the whole request path).
    const char *sub = (best_plen == 1 && d->prefix[0] == '/') ? path : path + best_plen;
    size_t sublen = pathlen - (size_t)(sub - path);
    const char *rel = sub;
    size_t rlen = sublen;
    if (rlen > 0 && rel[0] == '/') { rel++; rlen--; }

    if (memchr(rel, '\0', rlen)) return http_static_plain(400, "Bad Request", NULL);

    size_t dlen = 0;
    // Malformed escapes (and, below, invalid UTF-8) fall back to the raw
    // path exactly like the VM's `urlencoding::decode(..).unwrap_or_else`.
    char *decoded = http_pct_decode(rel, rlen, &dlen);
    if (!decoded || !zz_utf8_valid((const unsigned char *)decoded, dlen)) {
        free(decoded);
        decoded = (char *)malloc(rlen + 1);
        if (!decoded) return http_static_plain(500, "Internal Server Error", NULL);
        memcpy(decoded, rel, rlen);
        decoded[rlen] = '\0';
        dlen = rlen;
    }
    // An encoded NUL can only come from `%00`: the VM's `canonicalize`
    // rejects paths with interior NULs (404), and a C string would silently
    // truncate at it and serve a *different* file — so reject here.
    if (memchr(decoded, '\0', dlen)) {
        free(decoded);
        return http_static_plain(404, "Not Found", NULL);
    }

    // Any `..` segment is an attack signal → 403 (predictable for scanners).
    int traversal = 0;
    for (size_t i = 0;;) {
        size_t seg = i;
        while (i < dlen && decoded[i] != '/') i++;
        if (i - seg == 2 && decoded[seg] == '.' && decoded[seg + 1] == '.') {
            traversal = 1;
            break;
        }
        if (i >= dlen) break;
        i++;
    }
    if (traversal) {
        free(decoded);
        return http_static_plain(403, "Forbidden", NULL);
    }

    size_t nlen = 0;
    char *norm = http_norm_path(decoded, dlen, &nlen);
    free(decoded);
    if (!norm) return http_static_plain(500, "Internal Server Error", NULL);

    char *root = http_canon_path(d->dir);
    if (!root) {
        free(norm);
        return http_static_plain(404, "Not Found", NULL);
    }
    // Drop a trailing separator (`_fullpath` may keep the one the caller
    // wrote): the containment check compares components, so `root\` would
    // never match `root\file`. A filesystem root ("/", "C:\") keeps it.
    size_t rootlen = strlen(root);
    while (rootlen > 1 && http_is_path_sep(root[rootlen - 1])
           && !(rootlen == 3 && root[1] == ':')) {
        root[--rootlen] = '\0';
    }
    size_t flen = rootlen + 1 + nlen;
    char *fpath = (char *)malloc(flen + 1);
    if (!fpath) {
        free(root);
        free(norm);
        return http_static_plain(500, "Internal Server Error", NULL);
    }
    memcpy(fpath, root, rootlen);
    fpath[rootlen] = '/';
    memcpy(fpath + rootlen + 1, norm, nlen);
    fpath[flen] = '\0';
    free(norm);

    char *canon = http_canon_path(fpath);
    free(fpath);
    if (!canon) {
        free(root);
        return http_static_plain(404, "Not Found", NULL);
    }
    size_t clen = strlen(canon);
    // Component-wise containment (VM: `canon.starts_with(&root)`): an exact
    // match or a real separator after the root prefix — never a mere
    // string prefix (`/root2` must not pass for root `/root`).
    int contained = (clen == rootlen && memcmp(canon, root, rootlen) == 0)
                 || (clen > rootlen && memcmp(canon, root, rootlen) == 0
                     && http_is_path_sep(canon[rootlen]));
    free(root);
    if (!contained) {
        free(canon);
        return http_static_plain(403, "Forbidden", NULL);
    }

    struct stat st;
    if (stat(canon, &st) != 0) {
        free(canon);
        return http_static_plain(404, "Not Found", NULL);
    }
    // Directories need index.html (never list).
    if (http_is_dir(&st)) {
        static const char idx[] = "/index.html";
        size_t ilen = sizeof idx - 1;
        char *with_index = (char *)malloc(clen + ilen + 1);
        if (!with_index) {
            free(canon);
            return http_static_plain(500, "Internal Server Error", NULL);
        }
        memcpy(with_index, canon, clen);
        memcpy(with_index + clen, idx, ilen + 1);
        free(canon);
        canon = with_index;
        clen += ilen;
        if (stat(canon, &st) != 0) {
            free(canon);
            return http_static_plain(404, "Not Found", NULL);
        }
    }
    if (!zz_fs_is_regular(&st)) {
        free(canon);
        return http_static_plain(404, "Not Found", NULL);
    }

    long long len = (long long)st.st_size;
    if (len < 0) len = 0;
    long long mtime_ns = zz_fs_mtime_ns(&st);
    if (mtime_ns < 0) mtime_ns = 0;
    char etag[64];
    snprintf(etag, sizeof etag, "\"%llx-%llx\"",
             (unsigned long long)len, (unsigned long long)mtime_ns);
    const char *mime = http_static_mime(canon);

    zz_value out_hdrs = zz_dict_new();
    zz_dict_set(out_hdrs.dict, zz_str_static("Content-Type"),
                zz_str_new(mime, strlen(mime)));
    zz_dict_set(out_hdrs.dict, zz_str_static("ETag"),
                zz_str_static(etag));
    // Deliberately omit Accept-Ranges so that post-middlewares
    // (CORS / secure_headers via `with_headers`) can freely set/override
    // headers without contention from pre-existing entries — the VM's
    // test expects Access-Control-Allow-Origin to appear on static-file
    // responses served through serve_dir_at + cors().

    // Conditional: fresh cache → 304, empty body.
    if (http_none_match(headers, etag)) {
        zz_str *empty = str_alloc(0);
        zz_value resp = http_response_new(304, empty, out_hdrs);
        zz_release(&out_hdrs);
        zz_value owned = {ZZ_STR, {.s = empty}};
        zz_release(&owned);
        free(canon);
        return resp;
    }

    long long rstart = 0, rend = 0;
    int range = http_parse_range(headers, len, &rstart, &rend);
    if (range < 0) {
        char cr[64];
        snprintf(cr, sizeof cr, "bytes */%lld", len);
        free(canon);
        zz_release(&out_hdrs);
        return http_static_plain(416, "Range Not Satisfiable", cr);
    }

    FILE *f = fopen(canon, "rb");
    if (!f) {
        free(canon);
        zz_release(&out_hdrs);
        return http_static_plain(404, "Not Found", NULL);
    }
    long long want = range > 0 ? rend - rstart + 1 : len;
    if (range > 0 && http_fseek_set(f, rstart) != 0) {
        fclose(f);
        free(canon);
        zz_release(&out_hdrs);
        return http_static_plain(404, "Not Found", NULL);
    }
    zz_str *body = str_alloc((size_t)want);
    size_t rd = fread(zz_str_ptr(body), 1, (size_t)want, f);
    fclose(f);
    if (rd != (size_t)want) {
        // Raced shrink (or I/O error): don't emit a lying Content-Range.
        free(canon);
        zz_release(&out_hdrs);
        zz_value owned = {ZZ_STR, {.s = body}};
        zz_release(&owned);
        return http_static_plain(404, "Not Found", NULL);
    }
    zz_str_ptr(body)[rd] = '\0';
    body->len = rd;

    long status = 200;
    if (range > 0) {
        char cr[64];
        snprintf(cr, sizeof cr, "bytes %lld-%lld/%lld", rstart, rend, len);
        zz_dict_set(out_hdrs.dict, zz_str_static("Content-Range"),
                    zz_str_new(cr, strlen(cr)));
        status = 206;
    }
    free(canon);
    zz_value resp = http_response_new(status, body, out_hdrs);
    zz_release(&out_hdrs);
    zz_value owned = {ZZ_STR, {.s = body}};
    zz_release(&owned);
    return resp;
}

// Shared dispatch core: match, middleware chain, handler call. Returns an
// http.response object in all cases (VM http.test semantics). Sets
// *failed when the 500 came from the dispatcher itself (no route,
// middleware violation) as opposed to the handler — http.handle maps the
// former to .err and the latter to .ok, exactly like the VM.
// `peer` is the rate-limit key: the socket peer for live requests,
// "http.test" for in-process dispatch (same key the VM uses).
static zz_value http_dispatch(const char *method, const char *path, size_t pathlen,
                              zz_value body, zz_value headers, const char *peer,
                              int *failed);

// True for the boxed `http.response` object (VM: `Value::Response`).
static int http_is_response(zz_value v) {
    return v.tag == ZZ_OBJECT && v.obj && v.obj->type_name
           && strcmp(v.obj->type_name, "http.response") == 0;
}

// Post-middleware chain (response phase). Each middleware receives
// (request, response) — two args, exactly like the VM's `pipe_post`
// contract — and must return an http.response object.
static zz_value http_apply_post_middlewares(zz_value req, zz_value resp, int *failed) {
    for (int i = 0; i < g_http_post_middleware_count; i++) {
        // Hand the middleware its own share: the returned value may be the
        // argument itself (moved out of the closure's borrowed arg) or a
        // freshly built response. Keeping our ref until after validation
        // makes both cases safe (no use-after-free, no leak).
        zz_value args[2] = { req, zz_clone(resp) };
        zz_value pr = zz_call_closure(g_http_post_middlewares[i], args, 2);
        zz_release(&args[1]);
        if (http_is_response(pr)) {
            zz_release(&resp);
            resp = pr;
            continue;
        }
        char *disp = zz_value_to_string(&pr);
        char msg[256];
        snprintf(msg, sizeof msg,
                 "std.http: post-middleware returned `%.200s`, expected http.response", disp);
        free(disp);
        zz_release(&pr);
        zz_release(&resp);
        *failed = 1;
        return http_500(msg, strlen(msg));
    }
    return resp;
}

static zz_value http_dispatch(const char *method, const char *path, size_t pathlen,
                              zz_value body, zz_value headers, const char *peer,
                              int *failed) {
    *failed = 0;
    // Rate limit first, before route/middleware work (VM parity: no post
    // chain either).
    if (g_http_rate_enabled) {
        uint64_t retry_after = 0;
        if (http_rate_check(peer, &retry_after)) {
            return http_rate_limited(retry_after);
        }
    }
    // Split off '?query' (first '?' wins, like the VM's split_once).
    const char *qm = memchr(path, '?', pathlen);
    size_t plen = qm ? (size_t)(qm - path) : pathlen;
    zz_value query = (qm && (size_t)(qm - path) < pathlen)
        ? http_parse_query(qm + 1, pathlen - (plen + 1))
        : zz_dict_new();
    zz_value params = zz_dict_new();
    zz_value req = http_test_request(method, path, plen, body, headers, query, params);
    // Pre-middleware chain in registration order, before route/static
    // matching (VM parity). It sees an empty `params` dict; matched route
    // params are enriched afterwards, so handlers still get them.
    for (int i = 0; i < g_http_middleware_count; i++) {
        zz_value r = zz_call_closure(g_http_middlewares[i], &req, 1);
        if (r.tag == ZZ_RESULT_OK && r.payload) {
            zz_value inner = *r.payload;
            if (inner.tag == ZZ_DICT && inner.dict) {
                // Middleware returned a request dict. If it aliases req
                // (.ok(req) pass-through), retain req's dict so it survives
                // zz_release(&r) below (the Result's vbox releases its inner
                // value without having retained it). Otherwise deep-clone so
                // nested values (e.g. `query`) are independently owned.
                if (inner.dict != req.dict) {
                    int _dup_err = 0;
                    zz_value next = zz_clone_deep(inner, &_dup_err);
                    zz_release(&req);
                    req = next;
                } else {
                    zz_retain_dict(inner.dict);
                }
                zz_release(&r);
                continue;
            }
            char *disp = zz_value_to_string(&inner);
            char msg[256];
            snprintf(msg, sizeof msg,
                     "std.http: middleware returned `%.200s`, expected .ok or .err", disp);
            free(disp);
            zz_release(&req);
            zz_release(&r);
            *failed = 1;
            return http_500(msg, strlen(msg));
        }
        if (r.tag == ZZ_RESULT_ERR && r.payload) {
            zz_value inner = *r.payload;
            if (http_is_response(inner)) {
                // Same move-vs-clone hazard as the `.ok` branch above.
                zz_value out = zz_clone(inner);
                zz_release(&r);
                zz_release(&req);
                return out;
            }
            char *disp = zz_value_to_string(&inner);
            // 401 with the displayed value as the body.
            size_t dl = strlen(disp);
            zz_str *bb = str_alloc(dl);
            memcpy(zz_str_ptr(bb), disp, dl);
            zz_str_ptr(bb)[dl] = '\0';
            bb->len = dl;
            free(disp);
            zz_value hdrs = zz_dict_new();
            zz_value resp = http_response_new(401, bb, hdrs);
            zz_release(&hdrs);
            zz_release(&req);
            zz_release(&r);
            return resp;
        }
        // Non-Result middleware return.
        {
            char *disp = zz_value_to_string(&r);
            char msg[256];
            snprintf(msg, sizeof msg,
                     "std.http: middleware returned `%.200s`, expected .ok or .err", disp);
            free(disp);
            zz_release(&req);
            zz_release(&r);
            *failed = 1;
            return http_500(msg, strlen(msg));
        }
    }

    zz_value matched = zz_dict_new();
    zz_value handler = http_match_route(method, path, plen, matched);
    if (handler.tag == ZZ_UNIT) {
        // Path exists under another method → 405 with `Allow` (a normal
        // response, like the VM), not a dispatch failure. Checked before
        // static roots, exactly like the VM.
        if (http_matches_other_method(method, path, plen)) {
            char allow[128];
            http_allowed_methods(path, plen, allow, sizeof allow);
            zz_release(&req);
            zz_release(&matched);
            return http_405(allow);
        }
        // Static dir serve: longest matching prefix serves the file (any
        // matched prefix is final — 200/206/304/403/404/416 all come back).
        zz_value hdrs = http_dict_field(req, "headers");
        int static_matched = 0;
        zz_value static_resp = http_serve_static_file(path, plen, hdrs, &static_matched);
        zz_release(&hdrs);
        if (static_matched) {
            static_resp = http_apply_post_middlewares(req, static_resp, failed);
            zz_release(&req);
            zz_release(&matched);
            return static_resp;
        }
        zz_release(&req);
        zz_release(&matched);
        char msg[256];
        snprintf(msg, sizeof msg, "std.http: no route for %s %.*s", method, (int)plen, path);
        *failed = 1;
        return http_500(msg, strlen(msg));
    }
    // Enrich the request with matched route params (VM: only when present).
    if (matched.dict && matched.dict->len > 0 && req.tag == ZZ_DICT && req.dict) {
        // Value semantics: a middleware may still hold this request dict, so
        // detach before patching (`Arc::make_mut` in the VM). Uniquely-owned
        // headers (the normal path) patch in place.
        int can_patch = 1;
        if (req.dict->refs != 1) {
            zz_value fresh;
            if (zz_dict_is_arena(req.dict)) {
                fresh = zz_heal_for_move((zz_value){ZZ_DICT, {.dict = req.dict}});
            } else {
                fresh = zz_dict_dup_value(req.dict);
            }
            if (fresh.dict) {
                zz_release_dict(req.dict);
                req.dict = fresh.dict;
            } else {
                can_patch = 0;
            }
        }
        if (can_patch) {
            zz_dict_set(req.dict, zz_str_static("params"), matched);
            matched = zz_unit();
        }
    }
    zz_release(&matched);
    zz_value r = zz_call_closure(handler, &req, 1);
    zz_value resp = http_wrap_result(r);
    zz_release(&r);
    resp = http_apply_post_middlewares(req, resp, failed);
    zz_release(&req);
    return resp;
}

// ---- socket serve path (Step-2 true-AOT dispatch) ----
//
// The epoll workers parse real requests and run them through the same
// route table + middleware + ZZ closures as http.test (http_dispatch).
// Semantics mirror the VM's handle_connection_thread: 64 KB head cap
// (431), exact Content-Length bodies up to 50 MB (413), 100-continue,
// dispatch errors as 500, always-Connection: close, colored log lines,
// malloc_trim after >8 MB requests.

// Reason phrases — identical table to the VM's http_reason.
static const char *http_reason_phrase(long status) {
    switch (status) {
        case 100: return "Continue";
        case 200: return "OK";
        case 201: return "Created";
        case 204: return "No Content";
        case 301: return "Moved Permanently";
        case 304: return "Not Modified";
        case 400: return "Bad Request";
        case 401: return "Unauthorized";
        case 403: return "Forbidden";
        case 404: return "Not Found";
        case 405: return "Method Not Allowed";
        case 413: return "Payload Too Large";
        case 431: return "Headers Too Large";
        case 500: return "Internal Server Error";
        default: return "Error";
    }
}

// Append a decimal size_t to dst; returns bytes written. Replaces
// snprintf for the hot response header (printf machinery is ~100 ns
// per request we don't need to spend).
static size_t http_put_u64(char *dst, size_t v) {
    char tmp[20];
    int n = 0;
    do { tmp[n++] = (char)('0' + v % 10); v /= 10; } while (v);
    for (int i = 0; i < n; i++) dst[i] = tmp[n - 1 - i];
    return (size_t)n;
}

// Trim ASCII spaces/tabs (plus the \r left by \n-splitting) in place.
static void http_trim_span(const char **s, size_t *n) {
    while (*n > 0 && (**s == ' ' || **s == '\t' || **s == '\r')) { (*s)++; (*n)--; }
    while (*n > 0 && ((*s)[*n - 1] == ' ' || (*s)[*n - 1] == '\t' || (*s)[*n - 1] == '\r')) (*n)--;
}

// Scan the head for Content-Length (last wins; garbage → 0, like the
// VM's parse().unwrap_or(0)) and Expect: 100-continue. The request
// line itself is skipped so an absolute-form target (which contains
// ':') can never pollute the scan.
// Case-insensitive substring search (header values may be oddly
// cased: `Close`, `Keep-Alive`). Naive scan; values are short.
static int has_token_ci(const char *hay, size_t hn, const char *nd, size_t nn) {
    if (nn == 0 || hn < nn) return 0;
    for (size_t i = 0; i + nn <= hn; i++) {
        size_t k = 0;
        while (k < nn && (hay[i + k] | 32) == (nd[k] | 32)) k++;
        if (k == nn) return 1;
    }
    return 0;
}

static void http_scan_head(const char *head, size_t head_end,
                           size_t *content_length, int *expect_continue,
                           int *keep_alive) {
    *content_length = 0;
    *expect_continue = 0;
    // Version default: HTTP/1.1 persists, anything else closes.
    int keep = 0;
    size_t req_eol = 0;
    while (req_eol + 1 < head_end && !(head[req_eol] == '\r' && head[req_eol + 1] == '\n')) req_eol++;
    for (size_t j = 0; j + 9 <= req_eol; j++) {
        if (memcmp(head + j, " HTTP/", 6) == 0 && j + 9 <= head_end) {
            keep = (head[j + 6] == '1' && head[j + 7] == '.' && head[j + 8] == '1');
            break;
        }
    }
    size_t pos = 0;
    while (pos + 1 < head_end && !(head[pos] == '\r' && head[pos + 1] == '\n')) pos++;
    if (pos + 1 < head_end) pos += 2;
    while (pos + 1 < head_end) {
        size_t eol = pos;
        while (eol + 1 < head_end && !(head[eol] == '\r' && head[eol + 1] == '\n')) eol++;
        if (eol == pos) break;
        const char *colon = memchr(head + pos, ':', eol - pos);
        if (colon) {
            const char *ns = head + pos;
            size_t nn = (size_t)(colon - (head + pos));
            const char *vs = colon + 1;
            size_t vn = eol - (size_t)(colon + 1 - head);
            if (nn == 14 && zz_strncasecmp(ns, "content-length", 14) == 0) {
                http_trim_span(&vs, &vn);
                size_t v = 0;
                int ok = vn > 0;
                for (size_t k = 0; k < vn && ok; k++) {
                    if (vs[k] < '0' || vs[k] > '9') ok = 0;
                    else v = v * 10 + (size_t)(vs[k] - '0');
                }
                *content_length = ok ? v : 0;
            } else if (nn == 6 && zz_strncasecmp(ns, "expect", 6) == 0) {
                http_trim_span(&vs, &vn);
                if (vn == 12 && zz_strncasecmp(vs, "100-continue", 12) == 0) *expect_continue = 1;
            } else if (nn == 10 && zz_strncasecmp(ns, "connection", 10) == 0) {
                // Explicit Connection overrides the version default.
                // Trim only leading SP/TAB for token search (values short).
                const char *tvs = vs;
                size_t tvn = vn;
                while (tvn > 0 && (*tvs == ' ' || *tvs == '\t')) { tvs++; tvn--; }
                if (has_token_ci(tvs, tvn, "close", 5)) keep = 0;
                else if (has_token_ci(tvs, tvn, "keep-alive", 10)) keep = 1;
            }
        }
        pos = eol + 2;
    }
    if (keep_alive) *keep_alive = keep;
}

// Build the headers dict from the head (first-':' split, trimmed
// pairs, colon-less lines skipped — the VM's extract_headers exactly).
static zz_value http_build_headers_dict(const char *head, size_t head_end) {
    zz_value d = zz_dict_new();
    size_t pos = 0;
    while (pos + 1 < head_end && !(head[pos] == '\r' && head[pos + 1] == '\n')) pos++;
    if (pos + 1 < head_end) pos += 2;
    while (pos + 1 < head_end) {
        size_t eol = pos;
        while (eol + 1 < head_end && !(head[eol] == '\r' && head[eol + 1] == '\n')) eol++;
        if (eol == pos) break;
        const char *colon = memchr(head + pos, ':', eol - pos);
        if (colon) {
            const char *ns = head + pos;
            size_t nn = (size_t)(colon - (head + pos));
            const char *vs = colon + 1;
            size_t vn = eol - (size_t)(colon + 1 - head);
            http_trim_span(&ns, &nn);
            http_trim_span(&vs, &vn);
            zz_str *k = str_alloc(nn);
            memcpy(zz_str_ptr(k), ns, nn);
            zz_str_ptr(k)[nn] = '\0';
            k->len = nn;
            zz_str *v = str_alloc(vn);
            memcpy(zz_str_ptr(v), vs, vn);
            zz_str_ptr(v)[vn] = '\0';
            v->len = vn;
            zz_dict_set(d.dict, (zz_value){ZZ_STR, {.s = k}}, (zz_value){ZZ_STR, {.s = v}});
        }
        pos = eol + 2;
    }
    return d;
}

// Serialize a dispatch response object to wire bytes (malloc'd, *out_len
// set). Views the body in place — the caller must keep resp alive until
// the copy completes (it does: release happens after).
static char *http_serialize_response(zz_value *resp, size_t *out_len, int keep_alive) {
    long status = 500;
    zz_value st = zz_object_get_field(resp, "status");
    if (st.tag == ZZ_INT) status = (long)st.i;
    zz_release(&st);
    const char *body = "";
    size_t body_len = 0;
    zz_value t = zz_object_get_field(resp, "body");
    if (t.tag == ZZ_STR && t.s) {
        body = zz_str_cptr(t.s);
        body_len = t.s->len;
    }
    const char *reason = http_reason_phrase(status);
    zz_value h = zz_object_get_field(resp, "headers");
    size_t xlen = 0;
    if (h.tag == ZZ_DICT && h.dict) {
        for (size_t i = 0; i < h.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&h.dict->entries[i]);
            zz_value v = h.dict->entries[i].val;
            if (k && v.tag == ZZ_STR && v.s) {
                xlen += k->len + 2 + v.s->len + 2;
            }
        }
    }
    char hs[256];
    int hlen = snprintf(hs, sizeof hs,
        "HTTP/1.1 %ld %s\r\nContent-Length: %zu\r\nConnection: %s\r\n",
        status, reason, body_len, keep_alive ? "keep-alive" : "close");
    if (hlen < 0 || (size_t)hlen >= sizeof hs) {
        zz_release(&t);
        zz_release(&h);
        return NULL;
    }
    size_t total = (size_t)hlen + xlen + 2 + body_len;
    char *out = (char *)malloc(total + 1);
    if (!out) {
        zz_release(&t);
        zz_release(&h);
        return NULL;
    }
    memcpy(out, hs, (size_t)hlen);
    size_t off = (size_t)hlen;
    if (h.tag == ZZ_DICT && h.dict) {
        for (size_t i = 0; i < h.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&h.dict->entries[i]);
            zz_value v = h.dict->entries[i].val;
            if (k && v.tag == ZZ_STR && v.s) {
                memcpy(out + off, zz_str_cptr(k), k->len);
                off += k->len;
                memcpy(out + off, ": ", 2);
                off += 2;
                memcpy(out + off, zz_str_cptr(v.s), v.s->len);
                off += v.s->len;
                memcpy(out + off, "\r\n", 2);
                off += 2;
            }
        }
    }
    memcpy(out + off, "\r\n", 2);
    off += 2;
    if (body_len > 0) memcpy(out + off, body, body_len);
    off += body_len;
    out[off] = '\0';
    zz_release(&t);
    zz_release(&h);
    *out_len = total;
    return out;
}

// Plain-text error reply (400/413/431/500 paths). Drops any buffered
// request bytes so peak memory stays bounded, then arms the writer.
static void http_reply(Connection *c, long status, const char *body, size_t body_len) {
    const char *reason = http_reason_phrase(status);
    char hs[256];
    int hlen = snprintf(hs, sizeof hs,
        "HTTP/1.1 %ld %s\r\nContent-Type: text/plain\r\nContent-Length: %zu\r\nConnection: close\r\n\r\n",
        status, reason, body_len);
    if (hlen < 0 || (size_t)hlen >= sizeof hs) {
        free_connection(c);
        return;
    }
    char *out = (char *)malloc((size_t)hlen + body_len + 1);
    if (!out) {
        free_connection(c);
        return;
    }
    memcpy(out, hs, (size_t)hlen);
    if (body_len > 0) memcpy(out + (size_t)hlen, body, body_len);
    out[(size_t)hlen + body_len] = '\0';
    if (c->head_dyn) { free(c->head_dyn); c->head_dyn = NULL; }
    if (c->body_buf) { free(c->body_buf); c->body_buf = NULL; }
    c->head_len = 0;
    c->head_cap = 0;
    c->head_end = 0;
    c->body_len = 0;
    c->body_need = 0;
    c->wbuf = out;
    c->wlen = (size_t)hlen + body_len;
    c->wpos = 0;
    c->keep_alive = 0;
    c->state = CONN_WRITING;
}

// Head complete: validate the request line, size the body, then run or
// wait for it.
static void http_on_head(Connection *c) {
    const char *head = http_head_buf(c);
    const char *m;
    const char *tg;
    size_t ml;
    size_t tl;
    if (!http_parse_request_line(head, c->head_end, &m, &ml, &tg, &tl)) {
        http_reply(c, 400, "bad request", 11);
        return;
    }
    // Stash the parsed line for the handler (parse once): method
    // copy + target span into the head buffer. The buffer is untouched
    // between head completion and dispatch (bodies stream elsewhere).
    {
        size_t mcpy = ml < sizeof c->req_method - 1 ? ml : sizeof c->req_method - 1;
        memcpy(c->req_method, m, mcpy);
        c->req_method[mcpy] = '\0';
        c->req_tgt_off = (size_t)(tg - head);
        c->req_tgt_len = tl;
    }
    size_t cl = 0;
    int expect = 0;
    int ka = 0;
    http_scan_head(head, c->head_end, &cl, &expect, &ka);
    c->keep_alive = ka;
    if ((uint64_t)cl > g_http_limits.max_body_bytes) {
        http_reply(c, 413, "payload too large", 17);
        return;
    }
    if (expect && cl > 0) {
        // Best-effort interim: a dead client surfaces at body-read time.
        const char *cont = "HTTP/1.1 100 Continue\r\n\r\n";
        size_t off = 0;
        while (off < 25) {
            ssize_t n = zz_sock_write(c->fd, cont + off, 25 - off);
            if (n <= 0) break;
            off += (size_t)n;
        }
    }
    if (cl == 0) {
        c->req_consumed = c->head_end;
        http_run_handler(c);
        return;
    }
    char *bb = (char *)malloc(cl);
    if (!bb) {
        http_reply(c, 500, "internal error", 14);
        return;
    }
    size_t total = http_head_len(c);
    size_t tail = (c->head_end < total) ? total - c->head_end : 0;
    if (tail > cl) tail = cl;
    if (tail > 0) memcpy(bb, head + c->head_end, tail);
    c->body_buf = bb;
    c->body_len = tail;
    c->body_need = cl;
    if (tail >= cl) {
        c->req_consumed = c->head_end + tail;
        http_run_handler(c);
    } else {
        c->state = CONN_READING_BODY;
    }
}

// Full dispatch for a buffered request: ZZ handler runs inline in the
// worker; the response lands in wbuf (large) or the static write_buf
// (small). Persistence follows the fused head scan (HTTP/1.1 default).
static void http_run_handler(Connection *c) {
    long long t0 = 0;
    if (g_http_log_enabled) t0 = zz_mono_now();
    size_t req_bytes = c->body_need;
    // Request line stashed at head time (parse once): the head buffer is
    // still alive here; target length rides along for dispatch.
    const char *head = http_head_buf(c);
    const char *method = c->req_method;
    const char *tg = head + c->req_tgt_off;
    size_t tl = c->req_tgt_len;
    // Persistence stashed at head time by the fused scan (no rescan).
    // Enforce max_reqs_conn on the response that reaches the cap so the
    // final reply advertises close and the slot is reclaimed.
    c->reqs_served++;
    int keep_alive = c->keep_alive;
    if (c->reqs_served >= g_http_limits.max_reqs_conn) keep_alive = 0;
    // ── FAST PATH (socket only) ──
    // No middleware, matched entry provably ignores its request: skip
    // request-dict construction AND (for string results) the
    // response-object round-trip. Anything else falls through to full
    // dispatch below with identical semantics (http.test always takes
    // the full path, so parity is structural).
    long status = 500;
    size_t wlen = 0;
    char *wbuf = NULL;
    int fast_done = 0;
    // Zero-alloc probe: exact routes hit without touching the heap.
    // Param patterns (":id", "*") fall back to the allocating matcher
    // only when the exact probe misses.
    if (g_http_middleware_count == 0 && !g_http_rate_enabled) {
        const char *qm0 = memchr(tg, '?', tl);
        size_t plen0 = qm0 ? (size_t)(qm0 - tg) : tl;
        http_route_entry *fe = http_match_exact(method, tg, plen0);
        if (!fe) {
            zz_value fparams = zz_dict_new();
            fe = http_match_entry(method, tg, plen0, fparams);
            // Full matcher fills params; fast handlers ignore them.
            zz_release(&fparams);
        }
        if (fe && !fe->uses_req) {
            zz_value unit = zz_unit();
            zz_value r = zz_call_closure(fe->handler, &unit, 1);
            if (r.tag == ZZ_STR && r.s) {
                // Byte-parity with the slow path: status + CL +
                // Connection, then the text/plain Content-Type the
                // wrapper would inject, then blank + body. Assembled
                // by hand (no snprintf on the hot path).
                static const char h1[] = "HTTP/1.1 200 OK\r\nContent-Length: ";
                static const char h2ka[] = "\r\nConnection: keep-alive\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n";
                static const char h2cl[] = "\r\nConnection: close\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n";
                const char *h2 = keep_alive ? h2ka : h2cl;
                size_t h2len = keep_alive ? sizeof h2ka - 1 : sizeof h2cl - 1;
                char hs[128];
                size_t hoff = sizeof h1 - 1;
                memcpy(hs, h1, hoff);
                hoff += http_put_u64(hs + hoff, r.s->len);
                memcpy(hs + hoff, h2, h2len);
                hoff += h2len;
                {
                    size_t hlen = hoff;
                    size_t total = hlen + r.s->len;
                    if (total <= WRITE_BUF_SIZE) {
                        // Static per-connection buffer: zero malloc,
                        // zero free on reset (memory-efficient path).
                        memcpy(c->write_buf, hs, (size_t)hlen);
                        if (r.s->len > 0)
                            memcpy(c->write_buf + hlen, zz_str_cptr(r.s), r.s->len);
                        c->response_len = (int)total;
                        c->write_pos = 0;
                        status = 200;
                    } else {
                        char *out = (char *)malloc(total + 1);
                        if (out) {
                            memcpy(out, hs, (size_t)hlen);
                            memcpy(out + hlen, zz_str_cptr(r.s), r.s->len);
                            out[total] = '\0';
                            wbuf = out;
                            wlen = total;
                            status = 200;
                        }
                    }
                }
                zz_release(&r);
            } else {
                // Non-string result: wrap needs no request (proven
                // unread), then the normal object serialization.
                zz_value out = http_wrap_result(r);
                zz_release(&r);
                size_t wl2 = 0;
                char *wb2 = http_serialize_response(&out, &wl2, keep_alive);
                long st2 = 500;
                zz_value stv = zz_object_get_field(&out, "status");
                if (stv.tag == ZZ_INT) st2 = (long)stv.i;
                zz_release(&stv);
                zz_release(&out);
                if (wb2) {
                    if (wl2 <= WRITE_BUF_SIZE) {
                        memcpy(c->write_buf, wb2, wl2);
                        c->response_len = (int)wl2;
                        c->write_pos = 0;
                        free(wb2);
                        status = st2;
                    } else {
                        wbuf = wb2;
                        wlen = wl2;
                        status = st2;
                    }
                }
            }
            fast_done = 1;
        }
    }
    if (!fast_done) {
        // SLOW PATH: full dispatch (middleware present, req-using
        // handler, or route miss).
        zz_value headers = http_build_headers_dict(head, c->head_end);
        zz_str *bs;
        if (c->body_need > 0 && c->body_buf) {
            bs = str_alloc(c->body_need);
            memcpy(zz_str_ptr(bs), c->body_buf, c->body_need);
            zz_str_ptr(bs)[c->body_need] = '\0';
            bs->len = c->body_need;
        } else {
            bs = str_alloc(0);
        }
        zz_value bodyval = {ZZ_STR, {.s = bs}};
        int failed = 0;
        zz_value resp = http_dispatch(method, tg, tl, bodyval, headers, c->peer, &failed);
        zz_release(&bodyval);
        // The response owns its copies now — drop request bytes before
        // serializing so peak stays at one body, not two.
        if (c->head_dyn) { free(c->head_dyn); c->head_dyn = NULL; }
        if (c->body_buf) { free(c->body_buf); c->body_buf = NULL; }
        c->head_len = 0;
        c->head_cap = 0;
        c->head_end = 0;
        c->body_len = 0;
        c->body_need = 0;
        size_t wlen2 = 0;
        char *wbuf2 = http_serialize_response(&resp, &wlen2, keep_alive);
        long st3 = 500;
        zz_value stv3 = zz_object_get_field(&resp, "status");
        if (stv3.tag == ZZ_INT) st3 = (long)stv3.i;
        zz_release(&stv3);
        zz_release(&resp);
        if (wbuf2) {
            wbuf = wbuf2;
            wlen = wlen2;
            status = st3;
        }
    } else {
        // Fast path took over: same peak discipline (drop request bytes).
        if (c->head_dyn) { free(c->head_dyn); c->head_dyn = NULL; }
        if (c->body_buf) { free(c->body_buf); c->body_buf = NULL; }
        c->head_len = 0;
        c->head_cap = 0;
        c->head_end = 0;
        c->body_len = 0;
        c->body_need = 0;
    }
    if (!wbuf && c->response_len <= 0) {
        http_reply(c, 500, "internal error", 14);
        return;
    }
    // wbuf (malloc'd) takes precedence; otherwise the response already
    // sits in the per-connection static write_buf (small-response path).
    if (wbuf) {
        c->wbuf = wbuf;
        c->wlen = wlen;
        c->wpos = 0;
        c->write_pos = 0;
        c->response_len = 0;
    }
    c->keep_alive = keep_alive;
    c->state = CONN_WRITING;
    if (g_http_log_enabled) {
        long long t1 = zz_mono_now();
        double ms = (double)(t1 - t0);
        const char *cs = "\x1b[0m";
        if (status >= 200 && status < 300) cs = "\x1b[32m";
        else if (status >= 300 && status < 400) cs = "\x1b[33m";
        else if (status >= 400 && status < 500) cs = "\x1b[31m";
        else if (status >= 500 && status < 600) cs = "\x1b[35m";
        const char *qm = memchr(tg, '?', tl);
        size_t plen = qm ? (size_t)(qm - tg) : tl;
        fprintf(stderr, "%s[%ld] %s %.*s %s\x1b[0m %.2fms\n",
            cs, status, method, (int)plen, tg,
            http_reason_phrase(status), ms);
    }
    if (req_bytes > HTTP_TRIM_AFTER_BYTES) {
        // Same tripwire as the VM: large requests churn tens of MB
        // through this worker's heap; hand the freed pages back so a
        // few big publishes don't ratchet RSS forever.
#ifdef __linux__
        malloc_trim(0);
#endif
    }
}

// zz_http_test(server, method, path, body) → HttpResponse object.
// Mirrors the VM: query split off '?', middleware + handler dispatch,
// every outcome wrapped as a response (even "no route" → 500).
zz_value zz_http_test(zz_value server, zz_value method, zz_value path, zz_value body, int *err) {
    (void)server;
    if (method.tag != ZZ_STR || !method.s || path.tag != ZZ_STR || !path.s
        || body.tag != ZZ_STR || !body.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.test: expected (server, method, path, body) strings"));
    }
    int failed = 0;
    zz_value out = http_dispatch(zz_str_cptr(method.s), zz_str_cptr(path.s), path.s->len, body, zz_dict_new(), "http.test", &failed);
    *err = 0;
    return out;
}

// zz_http_test_req(server, method, path, headers, body) → HttpResponse.
// Like `http.test` but injects request headers — conditionals, ranges,
// auth flows — without a socket. Mirrors the VM's `http.test_req`.
zz_value zz_http_test_req(zz_value server, zz_value method, zz_value path,
                          zz_value headers, zz_value body, int *err) {
    (void)server;
    if (method.tag != ZZ_STR || !method.s || path.tag != ZZ_STR || !path.s
        || body.tag != ZZ_STR || !body.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.test_req: expected (server, method, path, headers, body)"));
    }
    if (headers.tag != ZZ_DICT || !headers.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.test_req: expected a headers dict"));
    }
    int failed = 0;
    zz_value out = http_dispatch(zz_str_cptr(method.s), zz_str_cptr(path.s), path.s->len, body, headers, "http.test", &failed);
    *err = 0;
    return out;
}

// zz_http_handle(server, method, path, body) → .ok(body str) | .err(msg).
// Mirrors the VM: dispatcher failures (no route, middleware violation)
// are .err, while a handler-produced response (any status) is .ok(text).
zz_value zz_http_handle(zz_value server, zz_value method, zz_value path, zz_value body, int *err) {
    (void)server;
    if (method.tag != ZZ_STR || !method.s || path.tag != ZZ_STR || !path.s
        || body.tag != ZZ_STR || !body.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.handle: expected (server, method, path, body) strings"));
    }
    int failed = 0;
    zz_value resp = http_dispatch(zz_str_cptr(method.s), zz_str_cptr(path.s), path.s->len, body, zz_dict_new(), "http.test", &failed);
    *err = 0;
    zz_value text = zz_object_get_field(&resp, "text");
    zz_value out;
    if (failed) {
        out = zz_variant_err(text.tag == ZZ_STR ? zz_clone(text) : zz_str_static("request failed"));
    } else {
        out = zz_variant_ok(text.tag == ZZ_STR ? zz_clone(text) : zz_str_static(""));
    }
    zz_release(&resp);
    return out;
}


// zz_http_pipe(server, middleware, err) — appends to the middleware chain
// (run in order by the test dispatcher; epoll workers in Step 2).
zz_value zz_http_pipe(zz_value server, zz_value middleware, int *err) {
    *err = 0;
    if (g_http_middleware_count < HTTP_MAX_MIDDLEWARE - 1) {
        g_http_middlewares[g_http_middleware_count++] = zz_clone(middleware);
    }
    return server;
}

// zz_http_pipe_post(server, middleware, err) — appends a post-middleware
// that runs AFTER the handler (response phase). Mirrors the VM's
// `http.pipe_post`.
zz_value zz_http_pipe_post(zz_value server, zz_value middleware, int *err) {
    *err = 0;
    if (g_http_post_middleware_count < HTTP_MAX_MIDDLEWARE - 1) {
        g_http_post_middlewares[g_http_post_middleware_count++] = zz_clone(middleware);
    }
    return server;
}

// zz_http_with_headers(res, extra_headers_dict, err) — returns a copy of
// `res` with `extra` merged in case-insensitively (extra wins). Mirrors
// the VM's `http.with_headers`.
zz_value zz_http_with_headers(zz_value resp, zz_value extra, int *err) {
    *err = 0;
    if (resp.tag != ZZ_OBJECT) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.with_headers: expected a response"));
    }
    zz_value st = zz_object_get_field(&resp, "status");
    if (st.tag != ZZ_INT) {
        zz_release(&st);
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.with_headers: not a response object"));
    }
    zz_release(&st);

    if (extra.tag != ZZ_DICT || !extra.dict) {
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.with_headers: expected a headers dict"));
    }

    zz_value out = zz_clone(resp);
    zz_value hdrs = zz_object_get_field(&out, "headers");
    if (hdrs.tag != ZZ_DICT || !hdrs.dict) {
        zz_release(&hdrs);
        zz_release(&out);
        *err = 1;
        return zz_variant_err(zz_str_static("std.http.with_headers: response has no headers"));
    }

    for (size_t k = 0; k < extra.dict->len; k++) {
        zz_str *ek = zz_dict_key_str(&extra.dict->entries[k]);
        if (!ek) continue;
        zz_value ev = extra.dict->entries[k].val;
        if (ev.tag != ZZ_STR || !ev.s) continue;

        // Case-insensitive merge: replace existing header, else append.
        int replaced = 0;
        for (size_t j = 0; j < hdrs.dict->len; j++) {
            zz_str *hk = zz_dict_key_str(&hdrs.dict->entries[j]);
            if (hk && zz_strcasecmp(zz_str_cptr(hk), zz_str_cptr(ek)) == 0) {
                zz_release(&hdrs.dict->entries[j].val);
                hdrs.dict->entries[j].val = zz_clone(ev);
                replaced = 1;
                break;
            }
        }
        if (!replaced) {
            zz_str *kclone = str_alloc(ek->len);
            memcpy(zz_str_ptr(kclone), zz_str_cptr(ek), ek->len);
            zz_str_ptr(kclone)[ek->len] = '\0';
            kclone->len = ek->len;
            zz_value vclone = zz_clone(ev);
            zz_dict_set(hdrs.dict, (zz_value){ZZ_STR, {.s = kclone}}, vclone);
        }
    }
    zz_release(&hdrs);
    return out;
}

// zz_http_log(server, enabled, err) — arms the per-request access log
// (same colored format as the VM) and returns the server for chaining.
zz_value zz_http_log(zz_value server, zz_value enabled, int *err) {
    *err = 0;
    g_http_log_enabled = zz_truthy(enabled) ? 1 : 0;
    return server;
}

// zz_http_rate_limit(server, max_requests, window_ms, err) — arms the
// per-peer token bucket. Validates like the VM (positive ints).
zz_value zz_http_rate_limit(zz_value server, zz_value max_requests,
                            zz_value window_ms, int *err) {
    *err = 0;
    if (max_requests.tag != ZZ_INT || max_requests.i <= 0 ||
        window_ms.tag != ZZ_INT || window_ms.i <= 0) {
        *err = 1;
        return server;
    }
    if (zz_mtx_lock(&g_http_rate_lock) == 0) {
        memset(g_http_rate_buckets, 0, sizeof g_http_rate_buckets);
        g_http_rate_count = 0;
        zz_mtx_unlock(&g_http_rate_lock);
    }
    g_http_rate_max_requests = (uint64_t)max_requests.i;
    g_http_rate_window_ms = (uint64_t)window_ms.i;
    g_http_rate_enabled = 1;
    return server;
}

// Parse `http.listen_cfg` options. Unknown keys and non-positive
// values are rejected like the VM's EvalError path.
static int http_apply_listen_opts(zz_value opts, int *err) {
    if (opts.tag != ZZ_DICT || !opts.dict) {
        *err = 1;
        return 0;
    }
    for (size_t i = 0; i < opts.dict->len; i++) {
        zz_str *k = zz_dict_key_str(&opts.dict->entries[i]);
        zz_value v = opts.dict->entries[i].val;
        if (!k || v.tag != ZZ_INT || v.i <= 0) {
            *err = 1;
            return 0;
        }
        const char *key = zz_str_cptr(k);
        size_t kl = k->len;
        uint64_t n = (uint64_t)v.i;
        if (kl == 7 && memcmp(key, "read_ms", 7) == 0) {
            g_http_limits.read_ms = n;
        } else if (kl == 13 && memcmp(key, "max_reqs_conn", 13) == 0) {
            g_http_limits.max_reqs_conn = n;
        } else if (kl == 14 && memcmp(key, "max_body_bytes", 14) == 0) {
            g_http_limits.max_body_bytes = n;
        } else if (kl == 11 && memcmp(key, "shutdown_ms", 11) == 0) {
            g_http_limits.shutdown_ms = n;
        } else {
            *err = 1;
            return 0;
        }
    }
    return 1;
}

// Shared blocking server loop. Limits are set by the public wrappers
// before this runs.
static zz_value http_listen_impl(zz_value port, int *err) {
    *err = 0;

    int p = (port.tag == ZZ_INT) ? (int)port.i : 8080;
    if (p <= 0 || p > 65535) p = 8080;

    // Ignore SIGPIPE to avoid crash on closed connections (POSIX only;
    // Windows has no SIGPIPE).
#ifndef ZZ_OS_WINDOWS
    signal(SIGPIPE, SIG_IGN);
#endif
    g_http_shutdown_requested = 0;
    atomic_store_explicit(&g_http_shutdown_signals, 0, memory_order_relaxed);
    http_install_shutdown_handlers();

    int listen_fd = zz_socket_open(AF_INET, SOCK_STREAM, 0);
    if (listen_fd < 0) {
        fprintf(stderr, "zz_http_listen: socket() failed: %s\n",
                zz_socket_strerror(zz_socket_errno()));
        return zz_unit();
    }

    int opt = 1;
    zz_setsockopt(listen_fd, SOL_SOCKET, SO_REUSEADDR, &opt, sizeof(opt));

    // SO_REUSEPORT lets bind() succeed even when a stale server still
    // holds the port, silently splitting traffic between old and new
    // processes (the classic "empty 200 / white screen" after rebuild).
    // Probe first: if something already answers on 127.0.0.1:port, warn
    // so the operator kills the stale workers or picks a free port.
    {
        int probe = zz_socket_open(AF_INET, SOCK_STREAM, 0);
        if (probe >= 0) {
            struct sockaddr_in paddr;
            memset(&paddr, 0, sizeof(paddr));
            paddr.sin_family = AF_INET;
            paddr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
            paddr.sin_port = htons((unsigned short)p);
            if (zz_connect(probe, (struct sockaddr *)&paddr, sizeof(paddr)) == 0) {
                fprintf(stderr,
                    "zz_http_listen: WARNING port %d already in use;"
                    " kill the old server or use a free port\n", p);
                fflush(stderr);
            }
            zz_close_socket(probe);
        }
    }

    // No SO_REUSEPORT: one process shares one listen fd across its
    // worker threads, so a stale server fails the bind loudly instead
    // of silently splitting traffic.
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = INADDR_ANY;
    addr.sin_port = htons((unsigned short)p);

    if (zz_bind(listen_fd, (struct sockaddr *)&addr, sizeof(addr)) < 0) {
        fprintf(stderr, "zz_http_listen: bind() failed on port %d: %s\n", p,
                zz_socket_strerror(zz_socket_errno()));
        zz_close_socket(listen_fd);
        return zz_unit();
    }

    if (zz_listen(listen_fd, 1024) < 0) {
        fprintf(stderr, "zz_http_listen: listen() failed: %s\n",
                zz_socket_strerror(zz_socket_errno()));
        zz_close_socket(listen_fd);
        return zz_unit();
    }

    // Set listen_fd non-blocking
    set_nonblock(listen_fd);

    g_http_server_running = 1;

#if defined(__linux__) && defined(__GLIBC__)
    // The fast path is malloc-free; the few overflow paths must not
    // sprout dozens of idle glibc arenas (64 MB virtual each).
    mallopt(M_ARENA_MAX, 2);
    // Return freed heap promptly (fast path barely allocates, so the
    // slightly eager threshold costs nothing on the hot path).
    mallopt(M_TRIM_THRESHOLD, 8192);
    // Return heap slop from one-time startup (route registration)
    // before workers fault their steady state.
    malloc_trim(0);
#endif
#ifdef __linux__
    http_cold_dep_trim();
#endif

    // Spawn workers and wait
    spawn_workers(listen_fd, p);

    g_http_server_running = 0;
    zz_close_socket(listen_fd);
    return zz_unit();
}

// zz_http_listen(server, port, err) — starts HTTP server with defaults,
// blocks forever (or until SIGINT/SIGTERM drains).
zz_value zz_http_listen(zz_value server, zz_value port, int *err) {
    (void)server;
    http_limits_default();
    return http_listen_impl(port, err);
}

// zz_http_listen_cfg(server, port, opts, err) — starts HTTP server with
// per-server limits from `opts`: read_ms, max_reqs_conn, max_body_bytes,
// shutdown_ms.
zz_value zz_http_listen_cfg(zz_value server, zz_value port, zz_value opts, int *err) {
    (void)server;
    *err = 0;
    http_limits_default();
    if (!http_apply_listen_opts(opts, err)) return zz_unit();
    return http_listen_impl(port, err);
}

// zz_http_listen_tls(server, port, cert, key, err) — starts an HTTPS server
// on `port` using the PEM cert/key files. Blocks until shutdown (SIGINT /
// SIGTERM). Handles one connection at a time: accept → read HTTP request →
// dispatch → write response → close. Mirrors the VM's rustls server
// (TLS 1.2/1.3, no client auth, ALPN http/1.1).
zz_value zz_http_listen_tls(zz_value server, zz_value port, zz_value cert,
                            zz_value key, int *err) {
    (void)server;
    *err = 0;

    if (!zz_tls_listen || !zz_tls_accept || !zz_tls_read || !zz_tls_write
        || !zz_tls_close || !zz_tls_listener_close) {
        return zz_variant_err(zz_str_static(
            "http.listen_tls: TLS support not linked (native-rt archive missing)"));
    }

    if (port.tag != ZZ_INT || cert.tag != ZZ_STR || !cert.s
        || key.tag != ZZ_STR || !key.s) {
        *err = 1;
        return zz_variant_err(zz_str_static(
            "http.listen_tls: expected (port: int, cert: str, key: str)"));
    }

    // Return .ok(unit) on clean shutdown, .err(str) on failure.

    int p = (int)port.i;
    if (p <= 0 || p > 65535) p = 8443;

    char addr[64];
    int addrlen = snprintf(addr, sizeof addr, "127.0.0.1:%d", p);
    zz_value addr_val = zz_str_new(addr, (size_t)addrlen);

    zz_value listener = zz_tls_listen(addr_val, cert, key, err);
    zz_release(&addr_val);
    if (*err || listener.tag != ZZ_INT) {
        if (!*err) *err = 1;
        return zz_variant_err(zz_str_static("http.listen_tls: tls_listen failed"));
    }
    int listener_id = (int)listener.i;

#ifndef ZZ_OS_WINDOWS
    signal(SIGPIPE, SIG_IGN);
#endif
    http_install_shutdown_handlers();
    g_http_server_running = 1;

    while (g_http_server_running && !g_http_shutdown_requested) {
        zz_value conn = zz_tls_accept(listener, err);
        if (*err || conn.tag != ZZ_INT) {
            if (g_http_shutdown_requested) break;
            *err = 0;
            continue;
        }
        int conn_id = (int)conn.i;

        // Read the full HTTP request (headers + body) up to 64 KiB.
        zz_value req_data = zz_tls_read(conn, zz_int(65536), err);
        if (*err || req_data.tag != ZZ_STR || !req_data.s) {
            zz_tls_close(conn, err);
            *err = 0;
            continue;
        }
        const char *req = zz_str_cptr(req_data.s);
        size_t req_len = req_data.s->len;

        // Minimal HTTP/1.1 parse: METHOD PATH HTTP/1.x\r\n...\r\n\r\n[body]
        const char *method_end = memchr(req, ' ', req_len);
        if (!method_end) {
            zz_tls_close(conn, err);
            zz_release(&req_data);
            *err = 0;
            continue;
        }
        size_t method_len = (size_t)(method_end - req);
        const char *path_start = method_end + 1;
        const char *path_end = memchr(path_start, ' ',
                                      req_len - (size_t)(path_start - req));
        if (!path_end) {
            zz_tls_close(conn, err);
            zz_release(&req_data);
            *err = 0;
            continue;
        }
        size_t path_len = (size_t)(path_end - path_start);

        // Body starts after \r\n\r\n.
        const char *header_end = zz_memmem(req, req_len, "\r\n\r\n", 4);
        const char *body_start =
            header_end ? header_end + 4 : req + req_len;
        size_t body_len =
            header_end ? (size_t)(req + req_len - body_start) : 0;

        zz_value headers = zz_dict_new();
        zz_value body_val =
            body_len > 0 ? zz_str_new(body_start, body_len)
                         : zz_str_new("", 0);

        int failed = 0;
        zz_value resp = http_dispatch(req, path_start, path_len, body_val,
                                      headers, "http.tls", &failed);
        zz_release(&body_val);
        zz_release(&headers);
        zz_release(&req_data);

        size_t wlen = 0;
        char *wbuf = http_serialize_response(&resp, &wlen, 0);
        long status = 500;
        zz_value stv = zz_object_get_field(&resp, "status");
        if (stv.tag == ZZ_INT) status = (long)stv.i;
        zz_release(&stv);
        zz_release(&resp);

        if (wbuf && wlen > 0) {
            zz_value data = zz_str_new(wbuf, wlen);
            zz_tls_write(conn, data, err);
            zz_release(&data);
            free(wbuf);
        }
        zz_tls_close(conn, err);
        *err = 0;
    }

    zz_tls_listener_close(listener, err);
    g_http_shutdown_requested = 0;
    g_http_server_running = 0;
    return zz_unit();
}

// zz_http_listen_tls_cfg(server, port, cert, key, opts, err) — listen_tls
// with per-server limits from `opts`.
zz_value zz_http_listen_tls_cfg(zz_value server, zz_value port, zz_value cert,
                                zz_value key, zz_value opts, int *err) {
    (void)server;
    *err = 0;

    if (!zz_tls_listen || !zz_tls_accept || !zz_tls_read || !zz_tls_write
        || !zz_tls_close || !zz_tls_listener_close) {
        return zz_variant_err(zz_str_static(
            "http.listen_tls_cfg: TLS support not linked (native-rt archive "
            "missing)"));
    }

    if (port.tag != ZZ_INT || cert.tag != ZZ_STR || !cert.s
        || key.tag != ZZ_STR || !key.s) {
        *err = 1;
        return zz_variant_err(zz_str_static(
            "http.listen_tls_cfg: expected (port: int, cert: str, key: str)"));
    }

    int p = (int)port.i;
    if (p <= 0 || p > 65535) p = 8443;

    // Apply listen opts (read_ms, max_reqs_conn, max_body_bytes,
    // shutdown_ms). These are best-effort for the single-connection TLS
    // server; shutdown_ms is honored by the shutdown-handler loop above.
    if (!http_apply_listen_opts(opts, err)) return zz_unit();

    char addr[64];
    int addrlen = snprintf(addr, sizeof addr, "127.0.0.1:%d", p);
    zz_value addr_val = zz_str_new(addr, (size_t)addrlen);

    zz_value listener = zz_tls_listen(addr_val, cert, key, err);
    zz_release(&addr_val);
    if (*err || listener.tag != ZZ_INT) {
        if (!*err) *err = 1;
        return zz_variant_err(zz_str_static("http.listen_tls_cfg: tls_listen failed"));
    }
    int listener_id = (int)listener.i;

#ifndef ZZ_OS_WINDOWS
    signal(SIGPIPE, SIG_IGN);
#endif
    http_install_shutdown_handlers();
    g_http_server_running = 1;

    while (g_http_server_running && !g_http_shutdown_requested) {
        zz_value conn = zz_tls_accept(listener, err);
        if (*err || conn.tag != ZZ_INT) {
            if (g_http_shutdown_requested) break;
            *err = 0;
            continue;
        }
        int conn_id = (int)conn.i;

        zz_value req_data = zz_tls_read(conn, zz_int(65536), err);
        if (*err || req_data.tag != ZZ_STR || !req_data.s) {
            zz_tls_close(conn, err);
            *err = 0;
            continue;
        }
        const char *req = zz_str_cptr(req_data.s);
        size_t req_len = req_data.s->len;

        const char *method_end = memchr(req, ' ', req_len);
        if (!method_end) {
            zz_tls_close(conn, err);
            zz_release(&req_data);
            *err = 0;
            continue;
        }
        size_t method_len = (size_t)(method_end - req);
        const char *path_start = method_end + 1;
        const char *path_end = memchr(path_start, ' ',
                                      req_len - (size_t)(path_start - req));
        if (!path_end) {
            zz_tls_close(conn, err);
            zz_release(&req_data);
            *err = 0;
            continue;
        }
        size_t path_len = (size_t)(path_end - path_start);

        const char *header_end = zz_memmem(req, req_len, "\r\n\r\n", 4);
        const char *body_start =
            header_end ? header_end + 4 : req + req_len;
        size_t body_len =
            header_end ? (size_t)(req + req_len - body_start) : 0;

        zz_value headers = zz_dict_new();
        zz_value body_val =
            body_len > 0 ? zz_str_new(body_start, body_len)
                         : zz_str_new("", 0);

        int failed = 0;
        zz_value resp = http_dispatch(req, path_start, path_len, body_val,
                                      headers, "http.tls", &failed);
        zz_release(&body_val);
        zz_release(&headers);
        zz_release(&req_data);

        size_t wlen = 0;
        char *wbuf = http_serialize_response(&resp, &wlen, 0);
        long status = 500;
        zz_value stv = zz_object_get_field(&resp, "status");
        if (stv.tag == ZZ_INT) status = (long)stv.i;
        zz_release(&stv);
        zz_release(&resp);

        if (wbuf && wlen > 0) {
            zz_value data = zz_str_new(wbuf, wlen);
            zz_tls_write(conn, data, err);
            zz_release(&data);
            free(wbuf);
        }
        zz_tls_close(conn, err);
        *err = 0;
    }

    zz_tls_listener_close(listener, err);
    g_http_shutdown_requested = 0;
    g_http_server_running = 0;
    return zz_unit();
}

// ===== MySQL client (wire protocol over TCP) =====
//
// Minimal MySQL client implementing the client half of the MySQL
// client/server protocol:
//   - TCP connection
//   - HandshakeV10 parsing + HandshakeResponse41 (mysql_native_password auth)
//   - COM_QUERY command + text resultset parsing
//   - COM_QUIT + close
//
// Supports mysql_native_password authentication only. caching_sha2_password
// and SSL/TLS are not supported; connections that require them will fail
// with a loud error.
//
// Connection handles are ZZ_DB opaque pointers to heap-allocated
// zz_mysql_conn structs (consistent with SQLite's zz_db_handle).
//
// The MySQL wire protocol runs over a TCP stream. We hold the
// ZZ_TCP_STREAM zz_value from zz_tcp_connect and pass it to
// zz_tcp_read/zz_tcp_write/zz_tcp_shutdown.

// Weak externs for the TCP functions provided by the embedded C runtime.
// Declared weak so programs that don't use mysql don't require the archive.
// (These have regular definitions in core.c when linked.)
__attribute__((weak)) zz_value zz_tcp_connect(zz_value addr, zz_value timeout_ms, int *err);
__attribute__((weak)) zz_value zz_tcp_write(zz_value id, zz_value data, int *err);
__attribute__((weak)) zz_value zz_tcp_read(zz_value id, zz_value max_bytes, int *err);
__attribute__((weak)) zz_value zz_tcp_shutdown(zz_value id, int *err);

typedef struct {
    zz_value stream;   // ZZ_TCP_STREAM value (owned, must be released)
} zz_mysql_conn;

#define ZZ_MAX_MYSQL_CONNS 16
static zz_mysql_conn *g_mysql_conns[ZZ_MAX_MYSQL_CONNS] = {NULL};

static zz_mysql_conn *zz_mysql_get_conn(zz_value db) {
    if (db.tag != ZZ_DB || !db.db) return NULL;
    zz_mysql_conn *c = (zz_mysql_conn *)db.db;
    for (int i = 0; i < ZZ_MAX_MYSQL_CONNS; i++) {
        if (g_mysql_conns[i] == c) return c;
    }
    return NULL;
}

static int zz_mysql_alloc_conn(zz_mysql_conn *c) {
    for (int i = 0; i < ZZ_MAX_MYSQL_CONNS; i++) {
        if (!g_mysql_conns[i]) {
            g_mysql_conns[i] = c;
            return i;
        }
    }
    return -1;
}

static void zz_mysql_free_conn(zz_mysql_conn *c, int *err) {
    if (!c) return;
    // Release the TCP stream value (calls zz_tcp_shutdown via release path)
    zz_release(&c->stream);
    for (int i = 0; i < ZZ_MAX_MYSQL_CONNS; i++) {
        if (g_mysql_conns[i] == c) {
            g_mysql_conns[i] = NULL;
            break;
        }
    }
    free(c);
}

// ---- low-level MySQL packet helpers -------------------------------------

// Read one MySQL packet from a TCP connection. Returns a freshly allocated
// zz_str containing the packet body (without the 4-byte header), or sets
// *err on failure. The caller owns the returned string.
static zz_value zz_mysql_read_packet(zz_value stream, int *err) {
    // Read 4-byte header: 3-byte length (little-endian) + 1-byte sequence id
    zz_value hdr = zz_tcp_read(stream, zz_int(4), err);
    if (*err || hdr.tag != ZZ_STR || !hdr.s || hdr.s->len < 4) {
        zz_release(&hdr);
        *err = 1;
        return zz_variant_err(zz_str_static("mysql: failed to read packet header"));
    }
    uint32_t plen = (uint32_t)hdr.s->len >= 4
        ? ((uint32_t)(unsigned char)zz_str_ptr(hdr.s)[0]
           | ((uint32_t)(unsigned char)zz_str_ptr(hdr.s)[1] << 8)
           | ((uint32_t)(unsigned char)zz_str_ptr(hdr.s)[2] << 16))
        : 0;
    zz_release(&hdr);

    if (plen == 0) {
        return zz_variant_err(zz_str_static("mysql: empty packet"));
    }
    if (plen > 16 * 1024 * 1024) {
        return zz_variant_err(zz_str_static("mysql: packet too large"));
    }

    zz_value body = zz_tcp_read(stream, zz_int((int)plen), err);
    if (*err || body.tag != ZZ_STR || !body.s || body.s->len != plen) {
        zz_release(&body);
        *err = 1;
        return zz_variant_err(zz_str_static("mysql: failed to read packet body"));
    }
    return body; // caller owns
}

// Write one MySQL packet to a TCP connection. Returns 0 on success, sets
// *err on failure.
static int zz_mysql_write_packet(zz_value stream, const char *data, uint32_t len, int *err) {
    if (len > 16 * 1024 * 1024) { *err = 1; return -1; }
    // Build header: 3-byte length + 1-byte sequence id (always 0 for now)
    char hdr[4];
    hdr[0] = (char)(len & 0xff);
    hdr[1] = (char)((len >> 8) & 0xff);
    hdr[2] = (char)((len >> 16) & 0xff);
    hdr[3] = 0; // sequence id

    // Write header
    zz_value hdr_val = zz_str_new(hdr, 4);
    zz_value write_res = zz_tcp_write(stream, hdr_val, err);
    zz_release(&hdr_val);
    if (*err) return -1;

    // Write body
    zz_value body_val = zz_str_new(data, len);
    write_res = zz_tcp_write(stream, body_val, err);
    zz_release(&body_val);
    if (*err) return -1;
    return 0;
}

// ---- SHA-1 (for mysql_native_password auth) -----------------------------

static void zz_mysql_sha1(const uint8_t *data, size_t len, uint8_t out[20]) {
    uint8_t msg[256 + 64]; // enough for typical inputs
    size_t mlen = 0;
    memcpy(msg + mlen, data, len); mlen += len;
    msg[mlen++] = 0x80;
    while (mlen % 64 != 56) msg[mlen++] = 0;
    uint64_t bit_len = (uint64_t)len * 8;
    for (int i = 7; i >= 0; i--) msg[mlen++] = (uint8_t)(bit_len >> (8 * i));

    uint32_t h[5] = {0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0};
    for (size_t chunk = 0; chunk < mlen; chunk += 64) {
        uint32_t w[80];
        for (int i = 0; i < 16; i++)
            w[i] = ((uint32_t)msg[chunk + i * 4] << 24)
                 | ((uint32_t)msg[chunk + i * 4 + 1] << 16)
                 | ((uint32_t)msg[chunk + i * 4 + 2] << 8)
                 | ((uint32_t)msg[chunk + i * 4 + 3]);
        for (int i = 16; i < 80; i++)
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]) << 1
                 | (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]) >> 31;
        uint32_t a = h[0], b = h[1], c = h[2], d = h[3], e = h[4];
        for (int i = 0; i < 80; i++) {
            uint32_t f, k;
            if (i < 20) { f = (b & c) | ((~b) & d); k = 0x5a827999; }
            else if (i < 40) { f = b ^ c ^ d; k = 0x6ed9eba1; }
            else if (i < 60) { f = (b & c) | (b & d) | (c & d); k = 0x8f1bbcdc; }
            else { f = b ^ c ^ d; k = 0xca62c1d6; }
            uint32_t tmp = ((a << 5) | (a >> 27)) + f + e + k + w[i];
            e = d; d = c; c = (b << 30) | (b >> 2); b = a; a = tmp;
        }
        h[0] += a; h[1] += b; h[2] += c; h[3] += d; h[4] += e;
    }
    for (int i = 0; i < 5; i++) {
        out[i * 4] = (uint8_t)(h[i] >> 24);
        out[i * 4 + 1] = (uint8_t)(h[i] >> 16);
        out[i * 4 + 2] = (uint8_t)(h[i] >> 8);
        out[i * 4 + 3] = (uint8_t)h[i];
    }
}

// ---- mysql_native_password auth token ----------------------------------

// token = SHA1(pw) XOR SHA1(seed + SHA1(SHA1(pw)))
static void zz_mysql_auth_token(const char *pw, size_t pw_len,
                                const uint8_t *seed, size_t seed_len,
                                uint8_t out[20]) {
    uint8_t hash1[20];
    zz_mysql_sha1((const uint8_t *)pw, pw_len, hash1);

    uint8_t hash2[20];
    zz_mysql_sha1(hash1, 20, hash2);

    // SHA1(seed + hash2)
    uint8_t combined[20 + 256];
    size_t clen = 0;
    memcpy(combined + clen, seed, seed_len); clen += seed_len;
    memcpy(combined + clen, hash2, 20); clen += 20;
    uint8_t hash3[20];
    zz_mysql_sha1(combined, clen, hash3);

    for (int i = 0; i < 20; i++)
        out[i] = hash1[i] ^ hash3[i];
}

// ---- std.sqlz.mysql.connect(conninfo: str) -> Db -----------------------
//
// conninfo format: "user:password@host:port/database" or
//                  "user@host:port/database" (no password)
//                  "host:port/database" (no user, no password)
//
zz_value zz_mysql_connect(zz_value conninfo, int *err) {
    *err = 0;

    if (!zz_tcp_connect || !zz_tcp_write || !zz_tcp_read || !zz_tcp_shutdown) {
        return zz_variant_err(zz_str_static(
            "mysql: TCP support not linked (native-rt archive missing)"));
    }

    if (conninfo.tag != ZZ_STR || !conninfo.s) {
        *err = 1;
        return zz_variant_err(zz_str_static("mysql: connect expects a conninfo string"));
    }

    const char *ci = zz_str_cptr(conninfo.s);
    size_t ci_len = conninfo.s->len;

    // Parse conninfo: "key=value key=value ..." (matches VM mysql_conn.rs
    // parse_kv). Supported keys: host, port, user, password, dbname.
    char user[256] = {0};
    char password[256] = {0};
    char host[256] = "127.0.0.1";
    int port = 3306;
    char database[256] = {0};

    size_t i = 0;
    while (i < ci_len) {
        // Skip whitespace
        while (i < ci_len && (ci[i] == ' ' || ci[i] == '\t' || ci[i] == '\n' || ci[i] == '\r')) i++;
        if (i >= ci_len) break;
        // Read key
        size_t ks = i;
        while (i < ci_len && ci[i] != '=' && ci[i] != ' ' && ci[i] != '\t' && ci[i] != '\n' && ci[i] != '\r') i++;
        size_t klen = i - ks;
        if (i >= ci_len || ci[i] != '=') {
            *err = 1;
            return zz_variant_err(zz_str_static("mysql: invalid conninfo (expected key=value)"));
        }
        i++; // skip '='
        // Read value
        size_t vs = i;
        char quote = 0;
        if (i < ci_len && (ci[i] == '\'' || ci[i] == '"')) {
            quote = ci[i];
            i++;
            vs = i;
        }
        while (i < ci_len) {
            if (quote && ci[i] == quote) {
                i++;
                break;
            }
            if (!quote && (ci[i] == ' ' || ci[i] == '\t' || ci[i] == '\n' || ci[i] == '\r')) break;
            i++;
        }
        size_t vlen = i - vs;
        if (klen == 0 || vlen == 0) continue;

        char key[64], val[512];
        if (klen >= sizeof(key)) klen = sizeof(key) - 1;
        if (vlen >= sizeof(val)) vlen = sizeof(val) - 1;
        memcpy(key, ci + ks, klen); key[klen] = 0;
        memcpy(val, ci + vs, vlen); val[vlen] = 0;

        if (strcmp(key, "host") == 0) {
            strncpy(host, val, sizeof(host) - 1);
        } else if (strcmp(key, "port") == 0) {
            port = atoi(val);
            if (port <= 0) port = 3306;
        } else if (strcmp(key, "user") == 0) {
            strncpy(user, val, sizeof(user) - 1);
        } else if (strcmp(key, "password") == 0) {
            strncpy(password, val, sizeof(password) - 1);
        } else if (strcmp(key, "dbname") == 0) {
            strncpy(database, val, sizeof(database) - 1);
        }
    }

    // Connect via TCP
    char addr[512];
    snprintf(addr, sizeof addr, "%s:%d", host, port);
    zz_value addr_val = zz_str_new(addr, strlen(addr));
    zz_value stream = zz_tcp_connect(addr_val, zz_int(10000), err);
    zz_release(&addr_val);
    if (*err || stream.tag != ZZ_RESULT_OK || !stream.payload) {
        if (!*err) *err = 1;
        return zz_variant_err(zz_str_static("mysql: connect failed"));
    }

    // Read handshake packet
    zz_value handshake = zz_mysql_read_packet(stream, err);
    if (*err) {
        zz_release(&stream);
        return zz_variant_err(zz_str_static("mysql: handshake read failed"));
    }
    const char *hs = zz_str_cptr(handshake.s);
    size_t hs_len = handshake.s->len;

    // Parse handshake: protocol_version(1) + server_version(null-term) +
    // connection_id(4) + auth_plugin_data_part_1(8) + filler(1) +
    // capability_flags(2) + character_set(1) + status_flags(2) +
    // auth_plugin_data_len(1) + reserved(10) +
    // auth_plugin_data_part_2(rest) + null + auth_plugin_name(null-term)
    size_t hs_pos = 1; // skip protocol_version
    // skip server_version (null-terminated)
    while (hs_pos < hs_len && hs[hs_pos] != 0) hs_pos++;
    hs_pos++; // skip null
    // connection_id(4)
    hs_pos += 4;
    // auth_plugin_data_part_1(8)
    const uint8_t *auth_part1 = (const uint8_t *)(hs + hs_pos);
    hs_pos += 8;
    // filler(1)
    hs_pos += 1;
    // capability_flags(2)
    uint16_t cap_flags = (uint16_t)((unsigned char)hs[hs_pos]
                                  | ((uint16_t)(unsigned char)hs[hs_pos + 1] << 8));
    hs_pos += 2;
    // character_set(1) + status_flags(2) + auth_plugin_data_len(1) + reserved(10)
    hs_pos += 1 + 2 + 1 + 10;
    // auth_plugin_data_part_2 (variable, until null)
    size_t auth_part2_start = hs_pos;
    while (hs_pos < hs_len && hs[hs_pos] != 0) hs_pos++;
    size_t auth_part2_len = hs_pos - auth_part2_start;
    hs_pos++; // skip null

    // Build full auth plugin data: part1(8) + part2(variable)
    uint8_t auth_data[200];
    size_t auth_data_len = 8 + auth_part2_len;
    memcpy(auth_data, auth_part1, 8);
    memcpy(auth_data + 8, hs + auth_part2_start, auth_part2_len);

    // Build auth response: mysql_native_password
    uint8_t token[20];
    zz_mysql_auth_token(password, strlen(password), auth_data, auth_data_len, token);

    // Build HandshakeResponse41 packet:
    // capability_flags(4) + max_packet_size(4) + character_set(1) +
    // reserved(23) + auth_plugin_data_len(1) + auth_plugin_data(n) +
    // user(null-terminated) + auth_response(n) + database(null-terminated)
    size_t resp_len = 4 + 4 + 1 + 23 + 1 + 1 + auth_data_len
                    + 1 + strlen(user) + 1 + 20 + 1 + (database[0] ? strlen(database) + 1 : 0);
    zz_release(&handshake);
    uint8_t *resp_buf = (uint8_t *)malloc(resp_len);
    if (!resp_buf) {
        zz_release(&stream);
        return zz_variant_err(zz_str_static("mysql: out of memory"));
    }
    size_t rp = 0;
    // capability_flags(4) - client flags
    uint32_t client_flags = 0;
    client_flags |= (1u << 0);  // CLIENT_LONG_PASSWORD
    client_flags |= (1u << 1);  // CLIENT_FOUND_ROWS
    client_flags |= (1u << 2);  // CLIENT_LONG_FLAG
    client_flags |= (1u << 3);  // CLIENT_CONNECT_WITH_DB
    client_flags |= (1u << 4);  // CLIENT_NO_SCHEMA
    client_flags |= (1u << 5);  // CLIENT_COMPRESS
    client_flags |= (1u << 6);  // CLIENT_ODBC
    client_flags |= (1u << 7);  // CLIENT_LOCAL_FILES
    client_flags |= (1u << 8);  // CLIENT_IGNORE_SPACE
    client_flags |= (1u << 9);  // CLIENT_PROTOCOL_41
    client_flags |= (1u << 10); // CLIENT_INTERACTIVE
    client_flags |= (1u << 11); // CLIENT_SSL
    client_flags |= (1u << 12); // CLIENT_IGNORE_SIGPIPE
    client_flags |= (1u << 13); // CLIENT_TRANSACTIONS
    client_flags |= (1u << 14); // CLIENT_RESERVED
    client_flags |= (1u << 15); // CLIENT_SECURE_CONNECTION
    client_flags |= (1u << 16); // CLIENT_MULTI_STATEMENTS
    client_flags |= (1u << 17); // CLIENT_MULTI_RESULTS
    client_flags |= (1u << 18); // CLIENT_PS_MULTI_RESULTS
    client_flags |= (1u << 19); // CLIENT_PLUGIN_AUTH
    client_flags |= (1u << 20); // CLIENT_CONNECT_ATTRS
    client_flags |= (1u << 21); // CLIENT_PLUGIN_AUTH_LENENC_CLIENT_DATA
    client_flags |= (1u << 22); // CLIENT_CAN_HANDLE_EXPIRED_PASSWORDS
    client_flags |= (1u << 23); // CLIENT_SANDBOX
    resp_buf[rp++] = (uint8_t)(client_flags & 0xff);
    resp_buf[rp++] = (uint8_t)((client_flags >> 8) & 0xff);
    resp_buf[rp++] = (uint8_t)((client_flags >> 16) & 0xff);
    resp_buf[rp++] = (uint8_t)((client_flags >> 24) & 0xff);
    // max_packet_size(4) - use 1MiB
    resp_buf[rp++] = 0x00; resp_buf[rp++] = 0x10; resp_buf[rp++] = 0x00; resp_buf[rp++] = 0x00;
    // character_set(1) - 33 = utf8
    resp_buf[rp++] = 33;
    // reserved(23)
    memset(resp_buf + rp, 0, 23); rp += 23;
    // auth_plugin_data_len(1)
    resp_buf[rp++] = (uint8_t)auth_data_len;
    // reserved(10) - already covered by the 23 above
    // auth_plugin_data(n)
    memcpy(resp_buf + rp, auth_data, auth_data_len); rp += auth_data_len;
    // user(null-terminated)
    if (user[0]) {
        resp_buf[rp++] = (uint8_t)strlen(user);
        memcpy(resp_buf + rp, user, strlen(user)); rp += strlen(user);
    } else {
        resp_buf[rp++] = 0;
    }
    // auth_response(n) - length-encoded integer for mysql_native_password
    resp_buf[rp++] = 20; // length = 20
    memcpy(resp_buf + rp, token, 20); rp += 20;
    // database(null-terminated)
    if (database[0]) {
        resp_buf[rp++] = (uint8_t)strlen(database);
        memcpy(resp_buf + rp, database, strlen(database)); rp += strlen(database);
    } else {
        resp_buf[rp++] = 0;
    }

    // Send handshake response
    if (zz_mysql_write_packet(stream, (const char *)resp_buf, (uint32_t)rp, err) != 0) {
        free(resp_buf);
        zz_release(&stream);
        return zz_variant_err(zz_str_static("mysql: handshake response write failed"));
    }
    free(resp_buf);

    // Read auth response (OK packet or ERR packet)
    zz_value auth_resp = zz_mysql_read_packet(stream, err);
    if (*err) {
        zz_release(&stream);
        return zz_variant_err(zz_str_static("mysql: auth response read failed"));
    }
    if (auth_resp.s->len < 1) {
        zz_release(&auth_resp);
        zz_release(&stream);
        return zz_variant_err(zz_str_static("mysql: empty auth response"));
    }
    uint8_t first_byte = (uint8_t)zz_str_ptr(auth_resp.s)[0];
    if (first_byte == 0x00) {
        // OK packet - auth successful
    } else if (first_byte == 0xff) {
        // ERR packet
        zz_release(&auth_resp);
        zz_release(&stream);
        return zz_variant_err(zz_str_static("mysql: authentication failed"));
    } else {
        // Unexpected - could be auth plugin switch request, etc.
        zz_release(&auth_resp);
        zz_release(&stream);
        return zz_variant_err(zz_str_static("mysql: unexpected auth response"));
    }
    zz_release(&auth_resp);

    // Allocate connection slot and return ZZ_DB handle
    zz_mysql_conn *c = (zz_mysql_conn *)calloc(1, sizeof(zz_mysql_conn));
    if (!c) {
        zz_release(&stream);
        return zz_variant_err(zz_str_static("mysql: out of memory"));
    }
    c->stream = stream;
    if (zz_mysql_alloc_conn(c) < 0) {
        zz_release(&stream);
        free(c);
        return zz_variant_err(zz_str_static("mysql: too many connections"));
    }
    zz_value db = {ZZ_DB, {.db = c}};
    return zz_variant_ok(db);
}

// ---- std.sqlz.mysql.exec(db: Db, sql: Str) -> Result<Int, Str> ---------
zz_value zz_mysql_exec(zz_value db, zz_value sql, int *err) {
    *err = 0;
    zz_mysql_conn *c = zz_mysql_get_conn(db);
    if (!c) {
        return zz_variant_err(zz_str_static("mysql: exec expects a valid db handle"));
    }
    if (sql.tag != ZZ_STR || !sql.s) {
        return zz_variant_err(zz_str_static("mysql: exec expects a SQL string"));
    }

    // Send COM_QUERY command
    // COM_QUERY = 0x03 followed by null-terminated SQL string
    size_t sql_len = sql.s->len;
    uint8_t *cmd_buf = (uint8_t *)malloc(1 + sql_len + 1);
    if (!cmd_buf) {
        return zz_variant_err(zz_str_static("mysql: out of memory"));
    }
    cmd_buf[0] = 0x03; // COM_QUERY
    memcpy(cmd_buf + 1, zz_str_cptr(sql.s), sql_len);
    cmd_buf[1 + sql_len] = 0; // null terminator

    if (zz_mysql_write_packet(c->stream, (const char *)cmd_buf, (uint32_t)(1 + sql_len + 1), err) != 0) {
        free(cmd_buf);
        return zz_variant_err(zz_str_static("mysql: query write failed"));
    }
    free(cmd_buf);

    // Read response: OK packet (0x00) or ERR packet (0xff)
    zz_value resp = zz_mysql_read_packet(c->stream, err);
    if (*err) {
        return zz_variant_err(zz_str_static("mysql: query response read failed"));
    }
    if (resp.s->len < 1) {
        zz_release(&resp);
        return zz_variant_err(zz_str_static("mysql: empty query response"));
    }
    uint8_t first_byte = (uint8_t)zz_str_ptr(resp.s)[0];
    if (first_byte == 0xff) {
        // ERR packet
        zz_release(&resp);
        return zz_variant_err(zz_str_static("mysql: query execution failed"));
    }
    // OK packet: parse affected rows (length-encoded integer)
    zz_release(&resp);
    return zz_variant_ok(zz_int(0)); // affected rows not parsed yet
}

// ---- std.sqlz.mysql.query(db: Db, sql: Str) -> Result<[T], Str> --------
zz_value zz_mysql_query(zz_value db, zz_value sql, int *err) {
    *err = 0;
    zz_mysql_conn *c = zz_mysql_get_conn(db);
    if (!c) {
        return zz_variant_err(zz_str_static("mysql: query expects a valid db handle"));
    }
    if (sql.tag != ZZ_STR || !sql.s) {
        return zz_variant_err(zz_str_static("mysql: query expects a SQL string"));
    }

    // Send COM_QUERY command
    size_t sql_len = sql.s->len;
    uint8_t *cmd_buf = (uint8_t *)malloc(1 + sql_len + 1);
    if (!cmd_buf) {
        return zz_variant_err(zz_str_static("mysql: out of memory"));
    }
    cmd_buf[0] = 0x03; // COM_QUERY
    memcpy(cmd_buf + 1, zz_str_cptr(sql.s), sql_len);
    cmd_buf[1 + sql_len] = 0; // null terminator

    if (zz_mysql_write_packet(c->stream, (const char *)cmd_buf, (uint32_t)(1 + sql_len + 1), err) != 0) {
        free(cmd_buf);
        return zz_variant_err(zz_str_static("mysql: query write failed"));
    }
    free(cmd_buf);

    // Read response: OK packet (0x00), ERR packet (0xff), or
    // resultset header (length-encoded column count)
    zz_value resp = zz_mysql_read_packet(c->stream, err);
    if (*err) {
        return zz_variant_err(zz_str_static("mysql: query response read failed"));
    }
    if (resp.s->len < 1) {
        zz_release(&resp);
        return zz_variant_err(zz_str_static("mysql: empty query response"));
    }
    uint8_t first_byte = (uint8_t)zz_str_ptr(resp.s)[0];
    if (first_byte == 0xff) {
        zz_release(&resp);
        return zz_variant_err(zz_str_static("mysql: query execution failed"));
    }
    if (first_byte == 0x00) {
        // OK packet - no results
        zz_release(&resp);
        return zz_variant_ok(zz_array_new());
    }
    // Resultset: parse column count (length-encoded integer)
    size_t pos = 0;
    uint64_t column_count = 0;
    // Simple length-encoded integer (1 byte for < 251)
    if (resp.s->len > pos) {
        column_count = (uint64_t)zz_str_ptr(resp.s)[pos];
        pos++;
    }
    // Skip column definitions (each ends with 0x00 or length-encoded)
    // ... (full column definition parsing not yet implemented)
    // Read until EOF packet (0xfe)
    zz_release(&resp);
    return zz_variant_ok(zz_array_new()); // empty result set for now
}

// ---- std.sqlz.mysql.close(db: Db) -> Result<Unit, Str> -----------------
zz_value zz_mysql_close(zz_value db, int *err) {
    *err = 0;
    zz_mysql_conn *c = zz_mysql_get_conn(db);
    if (!c) {
        return zz_variant_err(zz_str_static("mysql: close expects a valid db handle"));
    }
    // Send COM_QUIT
    uint8_t quit_cmd = 0x01;
    zz_tcp_write(c->stream, zz_str_new((const char *)&quit_cmd, 1), err);
    zz_mysql_free_conn(c, err);
    return zz_variant_ok(zz_unit());
}

// ---- entry --------------------------------------------------------------
static int zz_g_argc = 0;
static char **zz_g_argv = NULL;

int zz_run(void) {
    zz_main();
    int main_err = 0;
    if (zz_call_main())
        main_err = 1;
    return main_err;
}

// Map `main()`'s return value to a process exit code: `.err(e)` prints
// `e` (Display form, like the VM) to stderr and exits 1; anything else
// (`.ok(v)`, unit, …) exits 0.
int zz_main_result_code(zz_value r) {
    if (r.tag == ZZ_RESULT_ERR && r.payload) {
        char *msg = zz_value_to_display_string(r.payload);
        fprintf(stderr, "%s\n", msg ? msg : "<error>");
        free(msg);
        zz_release(&r);
        return 1;
    }
    zz_release(&r);
    return 0;
}

/// Print a `Result` error payload to stderr (Display form, like the VM) and
/// abort the process with exit code 1. Used for statement-position calls to
/// *raising* natives (`my.connect`, `http.listen_tls`, …): a native failure
/// raises in the VM, so the native must not silently store `Err` and
/// continue. Valid in any function, including the void top-level prelude
/// where `return` is not valid.
///
/// Only raising natives use this: natives whose VM counterpart wraps the
/// error as `Ok(Result(Err))` (e.g. `json.deep_get`, `json.parse`) return a
/// storable `Result` value instead, so they must NOT abort here.
void zz_native_err_abort(zz_value v) {
    if (v.tag == ZZ_RESULT_ERR && v.payload) {
        char *msg = zz_value_to_display_string(v.payload);
        fprintf(stderr, "%s\n", msg ? msg : "<error>");
        free(msg);
    }
    zz_release(&v);
    exit(1);
}

int main(int argc, char **argv) {
    zz_g_argc = argc;
    zz_g_argv = argv;
#ifdef ZZ_OS_WINDOWS
    // CRT text mode turns `\n` into `\r\n` on redirected streams. The VM
    // emits raw LF on every host, so pin the byte streams to match.
    _setmode(_fileno(stdout), _O_BINARY);
    _setmode(_fileno(stderr), _O_BINARY);
#endif
    return zz_run();
}
// ---- codegen shims ------------------------------------------------------
// Trap for reachable stdlib natives with no AOT implementation (VM-only
// Phase 3 HTTP surface, etc.). Returns a proper ZZ Result error value
// instead of aborting: callers can handle it with `.err()`/`match`, matching
// the VM which returns a catchable error for missing natives. Declared to
// return zz_value so call sites fit expression positions.
zz_value zz_unimplemented_native(const char *name) {
    return zz_variant_err(zz_str_static(name));
}
/// Native calls signal arg violations / runtime errors through `*err`.
/// `zz_call_native*` used to swallow it (err was a dead local); now we
/// abort like the VM does, so statement-position `arr.insert(5, "c")`
/// errors on AOT just like on the VM. `zz_call_native_spawn` is excluded:
/// its OOM degrades to a unit handle by design.
static inline void zz_native_err_from_code(zz_value r, int err) {
    if (err) {
        zz_release(&r);
        fprintf(stderr, "zz error: native call failed\n");
        exit(1);
    }
}

zz_value zz_call_native1(zz_value (*f)(zz_value, int *), zz_value a) {
    int err = 0;
    zz_value r = f(a, &err);
    zz_native_err_from_code(r, err);
    return r;
}

zz_value zz_call_native0(zz_value (*f)(zz_value, int *)) {
    int err = 0;
    zz_value r = f(zz_unit(), &err);
    zz_native_err_from_code(r, err);
    return r;
}

zz_value zz_call_native2(zz_value (*f)(zz_value, zz_value, int *), zz_value a, zz_value b) {
    int err = 0;
    zz_value r = f(a, b, &err);
    zz_native_err_from_code(r, err);
    return r;
}

zz_value zz_call_native3(zz_value (*f)(zz_value, zz_value, zz_value, int *), zz_value a, zz_value b, zz_value c) {
    int err = 0;
    zz_value r = f(a, b, c, &err);
    zz_native_err_from_code(r, err);
    return r;
}
// 4-arg natives (e.g. http.test/server+method+path+body). Same err
// discipline as the other shims: the callee signals arg violations
// through *err and the generated code checks it after the call.
zz_value zz_call_native4(zz_value (*f)(zz_value, zz_value, zz_value, zz_value, int *), zz_value a, zz_value b, zz_value c, zz_value d) {
    int err = 0;
    zz_value r = f(a, b, c, d, &err);
    zz_native_err_from_code(r, err);
    return r;
}
zz_value zz_call_native5(zz_value (*f)(zz_value, zz_value, zz_value, zz_value, zz_value, int *), zz_value a, zz_value b, zz_value c, zz_value d, zz_value e) {
    int err = 0;
    zz_value r = f(a, b, c, d, e, &err);
    zz_native_err_from_code(r, err);
    return r;
}
// 6-arg natives (e.g. str.classify/text+markers+bstart+bend+nested+whole).
// Same err discipline as the other shims.
zz_value zz_call_native6(zz_value (*f)(zz_value, zz_value, zz_value, zz_value, zz_value, zz_value, int *), zz_value a, zz_value b, zz_value c, zz_value d, zz_value e, zz_value g) {
    int err = 0;
    zz_value r = f(a, b, c, d, e, g, &err);
    zz_native_err_from_code(r, err);
    return r;
}
// Spawn-closure-literal fuse (`task.spawn(|...| ...)`): the lowerer passes
// the capture arrays straight through instead of building an intermediate
// closure value first. Same err discipline as the other shims (ignored:
// OOM degrades to a unit handle, exactly like a failed `make` would).
zz_value zz_call_native_spawn(zz_dispatch_fn fn, void **cells,
                              const unsigned char *kinds, const size_t *sizes,
                              size_t nenv, int is_green) {
    int err = 0;
    return zz_spawn_ex(fn, cells, kinds, sizes, nenv, is_green, &err);
}
// typeof(v) — return type name as string.
zz_value zz_typeof(zz_value v, int *err) {
    (void)err;
    const char *name;
    switch (v.tag) {
        case ZZ_UNIT: name = "unit"; break;
        case ZZ_INT: name = "int"; break;
        case ZZ_FLOAT: name = "float"; break;
        case ZZ_BOOL: name = "bool"; break;
        case ZZ_STR: name = "str"; break;
        case ZZ_ARRAY: name = "array"; break;
        case ZZ_DICT: name = "dict"; break;
        case ZZ_FUNC: name = "func"; break;
        case ZZ_NATIVE: name = "native"; break;
        case ZZ_OPTION_SOME: name = "option"; break;
        case ZZ_OPTION_NONE: name = "option"; break;
        case ZZ_RESULT_OK: name = "result"; break;
        case ZZ_RESULT_ERR: name = "result"; break;
        case ZZ_RANGE: name = "range"; break;
        case ZZ_JSON: name = "json"; break;
        case ZZ_TCP_STREAM: name = "tcp.stream"; break;
        case ZZ_TCP_LISTENER: name = "tcp.listener"; break;
        case ZZ_FILE: name = "file"; break;
        case ZZ_BYTES: name = "bytes"; break;
        case ZZ_VFS: name = "fs"; break;
        case ZZ_TUPLE: name = "tuple"; break;
        default: name = "unknown"; break;
    }
    return zz_str_static(name);
}

// clone(v) — deep copy returning a fully independent value (#267).
// Reads/binds share backing stores, so this is the explicit way to pin
// a snapshot regardless of ownership analysis. Cycle-safe via the
// dup memo (same helper as thread crossings).
zz_value zz_clone_deep(zz_value v, int *err) {
    zz_dup_entry inline_store[ZZ_DUP_INLINE_CAP] = {0};
    zz_dup_memo m = {inline_store, 0, ZZ_DUP_INLINE_CAP, 0};
    zz_value out = zz_value_dup_inner(v, err, &m);
    if (m.owned) free(m.items);
    return out;
}

// ---- weak references ----------------------------------------------------

// int(v) — parse to Option[int] (mirrors the VM `conv_int`).
// INT/FLOAT wrap in `.some`; STR trims ASCII whitespace then requires an
// optional sign + all-digits (Rust `parse::<i64>` semantics); everything
// else (BOOL, arrays, NONE, ...) yields `.none`. Strict full-consumption:
// "12abc"/"3.9"/"" all fail, matching `s.trim().parse::<i64>().ok()`.
zz_value zz_int_cast(zz_value v, int *err) {
    (void)err;
    switch (v.tag) {
        case ZZ_INT:
            return zz_variant_some(v);
        case ZZ_FLOAT: {
            double f = v.f;
            int64_t n;
            // Explicit isnan: never folds, regardless of FP flags
            // (-ffast-math is gone, but the guard must not depend on that).
            // NaN saturates to 0, infinities to the ends (matches the VM).
            if (isnan(f)) n = 0;
            else if (f >= (double)INT64_MAX) n = INT64_MAX;
            else if (f <= (double)INT64_MIN) n = INT64_MIN;
            else n = (int64_t)f;
            return zz_variant_some((zz_value){ZZ_INT, {.i = n}});
        }
        case ZZ_STR: {
            if (!v.s) return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
            const char *d = zz_str_cptr(v.s);
            size_t len = v.s->len;
            size_t start = 0, end = len;
            while (start < end) {
                char c = d[start];
                if (c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\v' || c == '\f') start++;
                else break;
            }
            while (end > start) {
                char c = d[end - 1];
                if (c == ' ' || c == '\t' || c == '\n' || c == '\r' || c == '\v' || c == '\f') end--;
                else break;
            }
            if (start >= end) return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
            int neg = 0;
            size_t pos = start;
            if (d[pos] == '+' || d[pos] == '-') {
                neg = (d[pos] == '-');
                pos++;
                if (pos >= end) return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
            }
            uint64_t limit = neg ? ((uint64_t)INT64_MAX) + 1u : (uint64_t)INT64_MAX;
            uint64_t acc = 0;
            for (; pos < end; pos++) {
                char c = d[pos];
                if (c < '0' || c > '9') return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
                unsigned digit = (unsigned)(c - '0');
                if (acc > (limit - digit) / 10u) return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
                acc = acc * 10u + digit;
            }
            int64_t n = neg ? (acc == limit ? INT64_MIN : -(int64_t)acc) : (int64_t)acc;
            return zz_variant_some((zz_value){ZZ_INT, {.i = n}});
        }
        default: return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
    }
}

// float(v) — cast to float. Returns an option: `.some(f)` on success,
// `.none` on invalid input (matches `zz_int_cast` / `int(v)`).
zz_value zz_float_cast(zz_value v, int *err) {
    (void)err;
    switch (v.tag) {
        case ZZ_FLOAT: return zz_variant_some(v);
        case ZZ_INT: return zz_variant_some((zz_value){ZZ_FLOAT, {.f = (double)v.i}});
        case ZZ_STR: {
            char *end;
            double n = strtod(zz_str_cptr(v.s), &end);
            if (end == zz_str_cptr(v.s)) {
                return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
            }
            return zz_variant_some((zz_value){ZZ_FLOAT, {.f = n}});
        }
        default: return (zz_value){ZZ_OPTION_NONE, {.payload = NULL}};
    }
}

// zz_float_widen(v) — lowerer-internal int→float widening for checker-recorded
// coercions (int arg passed to a float param). Returns a bare ZZ_FLOAT, never
// an option — coercion can't fail. Identity for non-int tags.
zz_value zz_float_widen(zz_value v) {
    if (v.tag == ZZ_INT) return (zz_value){ZZ_FLOAT, {.f = (double)v.i}};
    return v;
}

// Coerce a boxed zz_value to a raw C double, mirroring the VM's `to_float`:
// Int → (double)i, Float → f, anything else → 0.0.
double zz_val_to_double(zz_value v) {
    switch (v.tag) {
    case ZZ_INT:   return (double)v.i;
    case ZZ_FLOAT: return v.f;
    case ZZ_BOOL:  return v.b ? 1.0 : 0.0;
    default:       return 0.0;
    }
}

// bool(v) — cast to bool.
zz_value zz_bool_cast(zz_value v, int *err) {
    (void)err;
    switch (v.tag) {
        case ZZ_BOOL: return v;
        case ZZ_INT: return (zz_value){ZZ_BOOL, {.b = v.i != 0}};
        case ZZ_FLOAT: return (zz_value){ZZ_BOOL, {.b = v.f != 0.0}};
        case ZZ_STR: return (zz_value){ZZ_BOOL, {.b = v.s->len > 0}};
        case ZZ_ARRAY: return (zz_value){ZZ_BOOL, {.b = v.arr->len > 0}};
        case ZZ_DICT: return (zz_value){ZZ_BOOL, {.b = v.dict->len > 0}};
        default: return (zz_value){ZZ_BOOL, {.b = false}};
    }
}

// zz_str(v) — cast to string.
// PNSA: math.abs moved to pure-Zz (scalar.zz).
// C twin removed; symbol resolved from libzz_stdlib.a in AOT.

// math.sqrt(v)

// PNSA: math.floor/ceil/trunc/round moved to pure-Zz (rounding.zz).
// C twins removed; symbols resolved from libzz_stdlib.a in AOT.

// PNSA: math.signum moved to pure-Zz (scalar.zz).
// C twin removed; symbol resolved from libzz_stdlib.a in AOT.

// PNSA: math.clamp is now PureZz (generic <T: Ord> -> T).
// C twin removed; symbol resolved from libzz_stdlib.a in AOT.

// math.sin(x) → float


// math.log(x) → float (natural log)

// math.log10(x) → float

// math.random() → float in [0, 1)
// Deterministic LCG matching the Rust VM's math_random (MATH_RAND_SEED),
// so VM and AOT produce identical random sequences.
static uint64_t math_rand_state = 0x9E3779B97F4A7C15ULL;


// PNSA: math.is_nan / math.is_inf moved to pure-Zz (log.zz).
// C twins removed; symbols resolved from libzz_stdlib.a in AOT.


// math constants
zz_value zz_math_pi(zz_value unused, int *err) {
    (void)unused; (void)err;
    return (zz_value){ZZ_FLOAT, {.f = M_PI}};
}
zz_value zz_math_e(zz_value unused, int *err) {
    (void)unused; (void)err;
    return (zz_value){ZZ_FLOAT, {.f = M_E}};
}
zz_value zz_math_tau(zz_value unused, int *err) {
    (void)unused; (void)err;
    return (zz_value){ZZ_FLOAT, {.f = 2.0 * M_PI}};
}
zz_value zz_math_inf(zz_value unused, int *err) {
    (void)unused; (void)err;
    return (zz_value){ZZ_FLOAT, {.f = 1.0/0.0}};
}
zz_value zz_math_nan(zz_value unused, int *err) {
    (void)unused; (void)err;
    return (zz_value){ZZ_FLOAT, {.f = 0.0/0.0}};
}

// PNSA: math.isqrt moved to pure-Zz (int.zz).
// C twin removed; symbol resolved from libzz_stdlib.a in AOT.

// math.rand_range(min, max) → float

// PNSA: math.dot_product moved to pure-Zz (linalg.zz).
// C twin removed; symbol resolved from libzz_stdlib.a in AOT.

// PNSA: math.magnitude moved to pure-Zz (linalg.zz).
// C twin removed; symbol resolved from libzz_stdlib.a in AOT.

// PNSA: math.matrix_mul moved to pure-Zz (linalg.zz).

// env.get(name) — returns .some(val) or .none
zz_value zz_env_get(zz_value name, int *err) {
    (void)err;
    if (name.tag != ZZ_STR) return (zz_value){ZZ_OPTION_NONE, {0}};
    const char *val = getenv(zz_str_cptr(name.s));
    if (!val) return (zz_value){ZZ_OPTION_NONE, {0}};
    // Copy: the process environment may move under set/unset.
    return zz_variant_some(zz_str_new(val, strlen(val)));
}

// env.var(name) — returns .ok(val) or .err(msg)
zz_value zz_env_var(zz_value name, int *err) {
    (void)err;
    if (name.tag != ZZ_STR) return zz_variant_err(zz_str_static("env.var: expected string name"));
    const char *val = getenv(zz_str_cptr(name.s));
    if (!val) {
        // Build error message: "environment variable `NAME` not set"
        size_t nlen = name.s->len;
        const char *prefix = "environment variable `";
        const char *suffix = "` not set";
        size_t total = strlen(prefix) + nlen + strlen(suffix);
        char *msg = (char *)malloc(total + 1);
        memcpy(msg, prefix, strlen(prefix));
        memcpy(msg + strlen(prefix), zz_str_cptr(name.s), nlen);
        memcpy(msg + strlen(prefix) + nlen, suffix, strlen(suffix));
        msg[total] = '\0';
        return zz_variant_err(zz_str_owned(msg));
    }
    return zz_variant_ok(zz_str_static(val));
}

// env.args() — returns command-line arguments (excludes argv[0] binary name)
zz_value zz_env_args(zz_value unused, int *err) {
    (void)unused; (void)err;
    zz_value out = zz_array_new();
    for (int i = 1; i < zz_g_argc; i++) {
        zz_array_push(
            out.arr,
            zz_str_new(zz_g_argv[i], strlen(zz_g_argv[i]))
        );
    }
    return out;
}

// ---- cross-platform environment + OS identity (mirrors natives/env) --------
//
// POSIX on Unix-likes (`setenv`/`unsetenv`, `getcwd`/`chdir`,
// `readlink /proc/self/exe`, `_NSGetExecutablePath` on macOS, `environ`)
// and CRT/Win32 on Windows (`_putenv`, `GetCurrentDirectoryA`,
// `SetCurrentDirectoryA`, `GetModuleFileNameA`, `GetTempPathA`,
// `GetEnvironmentStringsA`). All returned strings are copies owned by
// the runtime (never aliases into `environ`/CRT buffers).

static int zz_env_key_valid(const char *k) {
    if (!k || !*k) return 0;
    for (const char *p = k; *p; p++) {
        if (*p == '=') return 0;
    }
    return 1;
}

// env.set(key, val) → Result<unit>
zz_value zz_env_set(zz_value name, zz_value val, int *err) {
    (void)err;
    if (name.tag != ZZ_STR || val.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    const char *k = zz_str_cptr(name.s);
    const char *v = zz_str_cptr(val.s);
    if (!zz_env_key_valid(k)) {
        size_t n = strlen("invalid environment variable name ``") + name.s->len + 1;
        char *msg = (char *)malloc(n);
        if (!msg) return zz_variant_err(zz_str_static("env.set: out of memory"));
        snprintf(msg, n, "invalid environment variable name `%s`", k);
        return zz_variant_err(zz_str_owned(msg));
    }
#ifdef ZZ_OS_WINDOWS
    size_t n = name.s->len + 1 + val.s->len + 1;
    char *kv = (char *)malloc(n);
    if (!kv) return zz_variant_err(zz_str_static("env.set: out of memory"));
    memcpy(kv, k, name.s->len);
    kv[name.s->len] = '=';
    memcpy(kv + name.s->len + 1, v, val.s->len + 1);
    int rc = _putenv(kv);
    free(kv);
    if (rc != 0) return zz_variant_err(zz_str_static("env.set: failed"));
#else
    // setenv copies both strings; lengths come from NUL-terminated
    // getters over length-tagged values — pass explicit slices via a
    // temporary NUL-terminated copy to honor embedded lengths exactly.
    char *kc = copy_cstr(k, name.s->len);
    char *vc = copy_cstr(v, val.s->len);
    int rc = -1;
    if (kc && vc) rc = setenv(kc, vc, 1);
    free(kc);
    free(vc);
    if (rc != 0) return zz_variant_err(zz_str_static("env.set: failed"));
#endif
    return zz_variant_ok(zz_unit());
}

// env.remove(key) / env.unset(key) — total, missing keys are no-ops.
zz_value zz_env_remove(zz_value name, int *err) {
    (void)err;
    if (name.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    const char *k = zz_str_cptr(name.s);
#ifdef ZZ_OS_WINDOWS
    size_t n = name.s->len + 2;
    char *kv = (char *)malloc(n);
    if (kv) {
        memcpy(kv, k, name.s->len);
        kv[name.s->len] = '=';
        kv[name.s->len + 1] = '\0';
        _putenv(kv); // `NAME=` deletes the variable; ignore errors
        free(kv);
    }
#else
    char *kc = copy_cstr(k, name.s->len);
    if (kc) {
        unsetenv(kc); // no-op when absent; no failure mode worth surfacing
        free(kc);
    }
#endif
    return zz_unit();
}

// env.vars() → Dict<str, str> (sorted by key, like the VM).
zz_value zz_env_vars(zz_value unused, int *err) {
    (void)unused; (void)err;
    zz_value out = zz_dict_new();
#ifdef ZZ_OS_WINDOWS
    char *block = GetEnvironmentStringsA();
    if (block) {
        for (char *p = block; *p; p += strlen(p) + 1) {
            // Skip the per-drive hidden entries (`=C:=C:\...`).
            if (*p == '=') continue;
            char *eq = strchr(p, '=');
            if (!eq) continue;
            size_t klen = (size_t)(eq - p), vlen = strlen(eq + 1);
            // VM strings are Unicode: non-UTF-8 entries are skipped there
            // too (`vars_os` + `into_string`), so skip them here for parity.
            if (!zz_utf8_valid((const unsigned char *)p, klen) ||
                !zz_utf8_valid((const unsigned char *)(eq + 1), vlen)) continue;
            zz_value k = zz_str_new(p, klen);
            zz_value v = zz_str_new(eq + 1, vlen);
            zz_dict_set(out.dict, k, v);
            // dict_set retains the key but takes ownership of the value.
            zz_release(&k);
        }
        FreeEnvironmentStringsA(block);
    }
#else
    extern char **environ;
    for (char **e = environ; e && *e; e++) {
        char *eq = strchr(*e, '=');
        if (!eq) continue;
        size_t klen = (size_t)(eq - *e), vlen = strlen(eq + 1);
        if (!zz_utf8_valid((const unsigned char *)*e, klen) ||
            !zz_utf8_valid((const unsigned char *)(eq + 1), vlen)) continue;
        zz_value k = zz_str_new(*e, klen);
        zz_value v = zz_str_new(eq + 1, vlen);
        zz_dict_set(out.dict, k, v);
        // dict_set retains the key but takes ownership of the value.
        zz_release(&k);
    }
#endif
    // Insertion order differs by platform (environ order vs block order);
    // the VM sorts by key, so sort here too for byte-exact parity. Dicts
    // preserve insertion order — rebuild sorted by MOVING entry structs
    // (ownership transfers; no refcount traffic, no double frees).
    size_t n = out.dict ? out.dict->len : 0;
    if (n > 1) {
        size_t *idx = (size_t *)malloc(n * sizeof(size_t));
        if (idx) {
            for (size_t i = 0; i < n; i++) idx[i] = i;
            // Insertion sort on key bytes (env blocks are small).
            for (size_t i = 1; i < n; i++) {
                size_t j = i;
                while (j > 0) {
                    zz_str *a = zz_dict_key_str(&out.dict->entries[idx[j - 1]]);
                    zz_str *b = zz_dict_key_str(&out.dict->entries[idx[j]]);
                    if (!a || !b) break; // env maps are {str: str}
                    size_t m = a->len < b->len ? a->len : b->len;
                    int c = memcmp(zz_str_cptr(a), zz_str_cptr(b), m);
                    if (c == 0) c = (a->len < b->len) ? -1 : (a->len > b->len);
                    if (c <= 0) break;
                    size_t t = idx[j - 1];
                    idx[j - 1] = idx[j];
                    idx[j] = t;
                    j--;
                }
            }
            zz_dict_entry *nen =
                (zz_dict_entry *)malloc(n * sizeof(zz_dict_entry));
            if (nen) {
                for (size_t i = 0; i < n; i++) nen[i] = out.dict->entries[idx[i]];
                free(out.dict->entries);
                out.dict->entries = nen;
                out.dict->cap = n;
            }
            free(idx);
        }
    }
    return out;
}

// env.cwd() → Result<str>
zz_value zz_env_cwd(zz_value unused, int *err) {
    (void)unused; (void)err;
#ifdef ZZ_OS_WINDOWS
    char buf[4096];
    DWORD n = GetCurrentDirectoryA((DWORD)sizeof buf, buf);
    if (n == 0 || n >= sizeof buf) {
        return zz_variant_err(zz_str_static("cannot read working directory"));
    }
    return zz_variant_ok(zz_str_new(buf, strlen(buf)));
#else
    char *p = getcwd(NULL, 0);
    if (!p) return zz_variant_err(zz_str_static("cannot read working directory"));
    zz_value v = zz_variant_ok(zz_str_new(p, strlen(p)));
    free(p);
    return v;
#endif
}

// env.set_cwd(path) → Result<unit>
zz_value zz_env_set_cwd(zz_value path, int *err) {
    (void)err;
    if (path.tag != ZZ_STR || !path.s) { *err = 1; return zz_unit(); }
    const char *p = zz_str_cptr(path.s);
#ifdef ZZ_OS_WINDOWS
    if (!SetCurrentDirectoryA(p)) {
        size_t n = strlen("fs:set_cwd:io_error: ") + strlen(p) + 1;
        char *msg = (char *)malloc(n);
        if (!msg) return zz_variant_err(zz_str_static("fs:set_cwd:io_error"));
        snprintf(msg, n, "fs:set_cwd:io_error: %s", p);
        return zz_variant_err(zz_str_owned(msg));
    }
#else
    if (chdir(p) != 0) {
        size_t n = strlen("fs:set_cwd:io_error: ") + strlen(p)
            + 2 + strlen(strerror(errno)) + 1;
        char *msg = (char *)malloc(n);
        if (!msg) return zz_variant_err(zz_str_static("fs:set_cwd:io_error"));
        snprintf(msg, n, "fs:set_cwd:io_error: %s (%s)", p, strerror(errno));
        return zz_variant_err(zz_str_owned(msg));
    }
#endif
    return zz_variant_ok(zz_unit());
}

// env.exe_path() → Result<str>
zz_value zz_env_exe_path(zz_value unused, int *err) {
    (void)unused; (void)err;
#ifdef ZZ_OS_WINDOWS
    char buf[32768];
    DWORD n = GetModuleFileNameA(NULL, buf, (DWORD)sizeof buf);
    if (n == 0 || n >= sizeof buf) {
        return zz_variant_err(zz_str_static("cannot read executable path"));
    }
    return zz_variant_ok(zz_str_new(buf, n));
#elif defined(__APPLE__)
    uint32_t size = 0;
    _NSGetExecutablePath(NULL, &size);
    char *buf = (char *)malloc(size > 0 ? size : 4096);
    if (!buf) return zz_variant_err(zz_str_static("cannot read executable path"));
    if (_NSGetExecutablePath(buf, &size) != 0) {
        free(buf);
        return zz_variant_err(zz_str_static("cannot read executable path"));
    }
    zz_value v = zz_variant_ok(zz_str_new(buf, strlen(buf)));
    free(buf);
    return v;
#else
    // Linux (and other /proc hosts): readlink sizes the exact buffer.
    char buf[4096];
    ssize_t n = readlink("/proc/self/exe", buf, sizeof buf - 1);
    if (n < 0) return zz_variant_err(zz_str_static("cannot read executable path"));
    buf[n] = '\0';
    return zz_variant_ok(zz_str_new(buf, (size_t)n));
#endif
}

// env.home_dir() → Option<str>
zz_value zz_env_home_dir(zz_value unused, int *err) {
    (void)unused; (void)err;
#ifdef ZZ_OS_WINDOWS
    const char *v = getenv("USERPROFILE");
#else
    const char *v = getenv("HOME");
#endif
    if (!v || !*v) return (zz_value){ZZ_OPTION_NONE, {0}};
    return zz_variant_some(zz_str_new(v, strlen(v)));
}

// env.temp_dir() → str (total: always has a fallback).
zz_value zz_env_temp_dir(zz_value unused, int *err) {
    (void)unused; (void)err;
#ifdef ZZ_OS_WINDOWS
    char buf[32768];
    DWORD n = GetTempPathA((DWORD)sizeof buf, buf);
    if (n == 0 || n >= sizeof buf) return zz_str_static("C:\\Windows\\Temp");
    // GetTempPathA ends with a backslash; strip it for a stable shape.
    while (n > 1 && (buf[n - 1] == '\\' || buf[n - 1] == '/')) buf[--n] = '\0';
    return zz_str_new(buf, n);
#else
    const char *v = getenv("TMPDIR");
    if (v && *v) return zz_str_new(v, strlen(v));
    return zz_str_static("/tmp");
#endif
}

// ---- std.test pro helpers (P2) -----------------------------------------
// Value convention (NOT abort): success → `.ok(v)`, failure → `.err(msg)`
// mirroring `zz_fs_*`. Sanitization mirrors `natives/test_helpers`.

static unsigned long long zz_test_counter = 0;

zz_value zz_test_temp_dir(zz_value prefix, int *err) {
    (void)err;
    const char *pre = "";
    size_t pre_len = 0;
    if (prefix.tag == ZZ_STR && prefix.s) {
        pre = zz_str_cptr(prefix.s);
        pre_len = prefix.s->len;
    } else if (prefix.tag != ZZ_STR) {
        *err = 1;
        return zz_unit();
    }
    // Sanitize into single component (max 64): separators/NUL → `_`.
    char clean[65];
    size_t cn = 0;
    if (pre_len == 0) {
        memcpy(clean, "zz-test", 7);
        cn = 7;
    } else {
        for (size_t i = 0; i < pre_len && cn < 64; i++) {
            char c = pre[i];
            clean[cn++] = (c == '/' || c == '\\' || c == '\0') ? '_' : c;
        }
    }
    clean[cn] = '\0';
    // Collapse `..` runs (bounded passes: length only shrinks).
    for (int pass = 0; pass < 4; pass++) {
        char *dot = strstr(clean, "..");
        if (!dot) break;
        dot[0] = '_';
        dot[1] = '_';
    }
    // Base dir (same rule as zz_env_temp_dir).
#ifdef ZZ_OS_WINDOWS
    char wbase[32768];
    DWORD wn = GetTempPathA((DWORD)sizeof wbase, wbase);
    const char *base;
    char basebuf[32768];
    if (wn == 0 || wn >= sizeof wbase) {
        base = "C:\\Windows\\Temp";
    } else {
        while (wn > 1 && (wbase[wn - 1] == '\\' || wbase[wn - 1] == '/')) wbase[--wn] = '\0';
        memcpy(basebuf, wbase, wn + 1);
        base = basebuf;
    }
#else
    const char *tmpd = getenv("TMPDIR");
    const char *base = (tmpd && *tmpd) ? tmpd : "/tmp";
#endif
    unsigned long long seq = __atomic_fetch_add(&zz_test_counter, 1ULL, __ATOMIC_RELAXED);
#ifdef ZZ_OS_WINDOWS
    unsigned long long pid = (unsigned long long)GetCurrentProcessId();
#else
    unsigned long long pid = (unsigned long long)getpid();
#endif
#ifdef ZZ_OS_WINDOWS
    unsigned long long nano = (unsigned long long)GetTickCount64() * 1000000ULL + seq;
#else
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    unsigned long long nano = (unsigned long long)ts.tv_nsec + seq;
#endif
    char path[4096];
    int n = snprintf(path, sizeof path, "%s/%s-%llu-%llu-%llu", base, clean, pid, seq, nano);
    if (n <= 0 || (size_t)n >= sizeof path) {
        return zz_variant_err(zz_str_static("test.temp_dir:path_too_long"));
    }
#ifdef ZZ_OS_WINDOWS
    int r = _mkdir(path);
#else
    int r = mkdir(path, 0700);
#endif
    if (r != 0) {
        char buf[4128];
        int m = snprintf(buf, sizeof buf, "test.temp_dir:io_error: %s (%s)", path, strerror(errno));
        if (m < 0) return zz_variant_err(zz_str_static("test.temp_dir:io_error"));
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)m)));
    }
    return zz_variant_ok(zz_str_new(path, (size_t)n));
}

zz_value zz_test_free_port(zz_value unused, int *err) {
    (void)unused;
    (void)err;
    int fd = zz_socket_open(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return zz_variant_err(zz_str_static("test.free_port:socket"));
    struct sockaddr_in sa;
    memset(&sa, 0, sizeof sa);
    sa.sin_family = AF_INET;
    sa.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    sa.sin_port = 0;
    if (zz_bind(fd, (struct sockaddr *)&sa, sizeof sa) != 0) {
        char buf[192];
        int n = snprintf(buf, sizeof buf, "test.free_port:bind: %s",
                         zz_socket_strerror(zz_socket_errno()));
        zz_close_socket(fd);
        if (n < 0) return zz_variant_err(zz_str_static("test.free_port:bind"));
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
    }
    zz_socklen_t sl = sizeof sa;
    if (getsockname(fd, (struct sockaddr *)&sa, &sl) != 0) {
        zz_close_socket(fd);
        return zz_variant_err(zz_str_static("test.free_port:addr"));
    }
    int port = ntohs(sa.sin_port);
    zz_close_socket(fd);
    if (port <= 0 || port > 65535) {
        return zz_variant_err(zz_str_static("test.free_port:addr"));
    }
    return zz_variant_ok(zz_int((int64_t)port));
}

// ---- snapshot assertion (P3) -------------------------------------------
// Mirrors `natives/assert::assert_snapshot_fn`: dir from $ZZ_SNAPSHOTS_DIR
// (else `./snapshots`), update on $ZZ_UPDATE_SNAPSHOTS=1, same name rules,
// same first-line messages. Mismatch body is a simple Left/Right pair
// (matching the C twin convention of zz_assert_eq, not the VM Myers diff);
// success paths are byte-identical and failure paths share the `error:`
// prefix + exit code.

static int zz_snap_name_valid(const char *s, size_t n) {
    if (n == 0 || n > 128) return 0;
    for (size_t i = 0; i < n; i++) {
        if (s[i] == '\0' || s[i] == '/' || s[i] == '\\') return 0;
    }
    // Reject `.`, `..`, and anything containing `..` (keeps both engines
    // trivially identical; legit `v1..v2` names are out of scope).
    if ((n == 1 && s[0] == '.') || (n == 2 && s[0] == '.' && s[1] == '.')) return 0;
    for (size_t i = 0; i + 1 < n; i++) {
        if (s[i] == '.' && s[i + 1] == '.') return 0;
    }
    return 1;
}

// mkdir -p (bounded depth; tolerates EEXIST races).
static int zz_snap_mkdir_p(const char *path) {
    char tmp[4096];
    size_t len = strlen(path);
    if (len == 0 || len >= sizeof tmp) return -1;
    memcpy(tmp, path, len + 1);
    for (size_t i = 1; i <= len; i++) {
        if (tmp[i] == '/' || tmp[i] == '\\' || tmp[i] == '\0') {
            char save = tmp[i];
            tmp[i] = '\0';
            if (strlen(tmp) > 0) {
#ifdef ZZ_OS_WINDOWS
                _mkdir(tmp);
#else
                if (mkdir(tmp, 0755) != 0 && errno != EEXIST) return -1;
#endif
            }
            tmp[i] = save;
        }
    }
    return 0;
}

zz_value zz_assert_snapshot(zz_value actual, zz_value name, int *err) {
    (void)err;
    if (actual.tag != ZZ_STR || !actual.s || name.tag != ZZ_STR || !name.s) {
        char *as = zz_value_to_string(&actual);
        char *ns = zz_value_to_string(&name);
        fprintf(stderr, "error: `assert_snapshot` expects `str` (actual, name), got (%s, %s)\n", as, ns);
        free(as);
        free(ns);
        fflush(stderr);
        exit(1);
    }
    const char *nptr = zz_str_cptr(name.s);
    size_t nlen = name.s->len;
    if (!zz_snap_name_valid(nptr, nlen)) {
        fprintf(stderr, "error: `assert_snapshot` expects a snapshot name without path separators (`/`, `\\`, `..`)\n");
        fflush(stderr);
        exit(1);
    }
    char namebuf[129];
    memcpy(namebuf, nptr, nlen);
    namebuf[nlen] = '\0';
    const char *dir = getenv("ZZ_SNAPSHOTS_DIR");
    if (!dir || !*dir) dir = "snapshots";
    char path[4352];
    int pn = snprintf(path, sizeof path, "%s/%s.snap", dir, namebuf);
    if (pn <= 0 || (size_t)pn >= sizeof path) {
        fprintf(stderr, "error: test.snapshot: snapshot path too long\n");
        fflush(stderr);
        exit(1);
    }
    const char *upd = getenv("ZZ_UPDATE_SNAPSHOTS");
    const char *abuf = zz_str_cptr(actual.s);
    size_t alen = actual.s->len;
    if (upd && strcmp(upd, "1") == 0) {
        // Split dir for mkdir (path is "<dir>/<name>.snap").
        char dbuf[4224];
        size_t dn = (size_t)pn - (nlen + 6);
        if (dn >= sizeof dbuf) {
            fprintf(stderr, "error: test.snapshot: snapshot path too long\n");
            fflush(stderr);
            exit(1);
        }
        memcpy(dbuf, path, dn);
        dbuf[dn] = '\0';
        if (zz_snap_mkdir_p(dbuf) != 0) {
            fprintf(stderr, "error: test.snapshot: cannot create snapshots dir\n");
            fflush(stderr);
            exit(1);
        }
        FILE *f = fopen(path, "wb");
        if (!f) {
            fprintf(stderr, "error: test.snapshot: cannot write snapshot \"%s\"\n", namebuf);
            fflush(stderr);
            exit(1);
        }
        if (alen > 0 && fwrite(abuf, 1, alen, f) != alen) {
            fclose(f);
            fprintf(stderr, "error: test.snapshot: cannot write snapshot \"%s\"\n", namebuf);
            fflush(stderr);
            exit(1);
        }
        fclose(f);
        return zz_unit();
    }
    FILE *f = fopen(path, "rb");
    if (!f) {
        fprintf(stderr, "error: Snapshot missing: \"%s\" (run with --update-snapshots to create)\n", namebuf);
        fflush(stderr);
        exit(1);
    }
    fseek(f, 0, SEEK_END);
    long sz = ftell(f);
    fseek(f, 0, SEEK_SET);
    if (sz < 0) sz = 0;
    char *exp = (char *)malloc((size_t)sz + 1);
    if (!exp) {
        fclose(f);
        fprintf(stderr, "error: test.snapshot: out of memory\n");
        fflush(stderr);
        exit(1);
    }
    size_t got = fread(exp, 1, (size_t)sz, f);
    fclose(f);
    int same = (got == alen) && (alen == 0 || memcmp(exp, abuf, alen) == 0);
    if (same) {
        free(exp);
        return zz_unit();
    }
    // Binary-safe body: lengths + raw bytes (VM renders a Myers diff here;
    // the C twin keeps the same first line, `error:` prefix, and exit code,
    // matching the zz_assert_eq twin convention).
    fprintf(stderr, "error: Assertion Failed: Snapshot mismatch for \"%s\"\n", namebuf);
    fprintf(stderr, "- Stored (%zu bytes):\n", got);
    if (got > 0) fwrite(exp, 1, got, stderr);
    fprintf(stderr, "\n+ Actual (%zu bytes):\n", alen);
    if (alen > 0) fwrite(abuf, 1, alen, stderr);
    fprintf(stderr, "\n");
    free(exp);
    fflush(stderr);
    exit(1);
}

// ---- std.test pro helpers: black_box -----------------------------------
// Optimization barrier for benchmarks (mirrors `test.black_box`): the
// identity function the C compiler cannot see through. The volatile store
// of the value's address forces clang to materialize `v` (it cannot prove
// the address doesn't escape), and the memory clobber stops load/store
// motion across the call — the standard DoNotOptimize shape. Without this,
// clang eliminates side-effect-free bench bodies and AOT timings measure
// nothing while the VM measures the real work.
static zz_value const * volatile zz_black_box_ptr;

zz_value zz_black_box(zz_value v, int *err) {
    (void)err;
    zz_black_box_ptr = &v;
#if !defined(ZZ_OS_WINDOWS)
    __asm__ volatile("" : : "r"(&v) : "memory");
#endif
    return zz_clone(v);
}

// env.user() → Option<str>
zz_value zz_env_user(zz_value unused, int *err) {
    (void)unused; (void)err;
#ifdef ZZ_OS_WINDOWS
    const char *v = getenv("USERNAME");
    if (!v || !*v) return (zz_value){ZZ_OPTION_NONE, {0}};
    return zz_variant_some(zz_str_new(v, strlen(v)));
#else
    const char *v = getenv("USER");
    if (!v || !*v) v = getenv("LOGNAME");
    if (!v || !*v) return (zz_value){ZZ_OPTION_NONE, {0}};
    return zz_variant_some(zz_str_new(v, strlen(v)));
#endif
}

// env.os() → str (target platform, matching `sys.os()` values).
zz_value zz_env_os(zz_value unused, int *err) {
    (void)unused; (void)err;
#ifdef ZZ_OS_WINDOWS
    return zz_str_static("windows");
#elif defined(__APPLE__)
    return zz_str_static("macos");
#elif defined(__linux__)
    return zz_str_static("linux");
#else
    return zz_str_static("unknown");
#endif
}

// env.arch() → str (target CPU, matching `sys.arch()` values).
zz_value zz_env_arch(zz_value unused, int *err) {
    (void)unused; (void)err;
#if defined(__x86_64__) || defined(_M_X64)
    return zz_str_static("x86_64");
#elif defined(__i386__) || defined(_M_IX86)
    return zz_str_static("x86");
#elif defined(__aarch64__) || defined(_M_ARM64)
    return zz_str_static("aarch64");
#else
    return zz_str_static("unknown");
#endif
}

// Render a printed `.err(payload)` as a readable, hinted diagnostic and
// abort (exit 1). Structured `fs:<op>:<code>: <detail>` payloads become
// `cannot <verb> '<detail>': <reason>` + `hint: ...`; anything else
// surfaces verbatim with a generic recovery hint. Colors apply when
// stderr is a terminal, matching the CLI diagnostic renderer.
// (Defined here — after the socket include block — for isatty/fileno.)
static void zz_throw_printed_err(const zz_value *payload) {
    char text[1024];
    if (payload->tag == ZZ_STR && payload->s) {
        size_t n = payload->s->len < sizeof(text) - 1 ? payload->s->len : sizeof(text) - 1;
        memcpy(text, zz_str_cptr(payload->s), n);
        text[n] = '\0';
    } else {
        snprintf(text, sizeof text, "<non-string error>");
    }
    // Split `fs:<op>:<code>: <detail>`.
    const char *verb = NULL;
    const char *reason = NULL;
    const char *hint = NULL;
    char detail[768] = "";
    if (strncmp(text, "fs:", 3) == 0) {
        char *op_end = strchr(text + 3, ':');
        if (op_end) {
            char *code_end = strchr(op_end + 1, ':');
            if (code_end) {
                *op_end = '\0';
                *code_end = '\0';
                const char *op = text + 3;
                const char *code = op_end + 1;
                snprintf(detail, sizeof detail, "%s", code_end + 1);
                // Trim one leading space from "<code>: <detail>".
                if (detail[0] == ' ') memmove(detail, detail + 1, strlen(detail));
                if (strcmp(op, "read") == 0 || strcmp(op, "read_bytes") == 0) verb = "read";
                else if (strcmp(op, "write") == 0) verb = "write to";
                else if (strcmp(op, "append") == 0) verb = "append to";
                else if (strcmp(op, "copy") == 0) verb = "copy";
                else if (strcmp(op, "move") == 0 || strcmp(op, "rename") == 0) verb = "move";
                else if (strcmp(op, "remove") == 0 || strcmp(op, "remove_file") == 0) verb = "remove";
                else if (strcmp(op, "mkdir") == 0 || strcmp(op, "mkdir_all") == 0) verb = "create directory";
                else if (strcmp(op, "read_dir") == 0 || strcmp(op, "readdir") == 0) verb = "list directory";
                else if (strcmp(op, "remove_dir_all") == 0) verb = "remove directory";
                else if (strcmp(op, "walk_dir") == 0) verb = "walk directory";
                else if (strcmp(op, "stat") == 0) verb = "stat";
                else if (strcmp(op, "open") == 0) verb = "open";
                else if (strcmp(op, "read_chunk") == 0) verb = "read from file";
                else if (strcmp(op, "write_chunk") == 0) verb = "write to file";
                else if (strcmp(op, "seek") == 0) verb = "seek in file";
                else if (strcmp(op, "flush") == 0) verb = "flush file";
                else if (strcmp(op, "close") == 0) verb = "close file";
                if (strcmp(code, "not_found") == 0) {
                    reason = "no such file or directory";
                    hint = "check that the path is correct — relative paths resolve from the current working directory";
                } else if (strcmp(code, "permission_denied") == 0) {
                    reason = "permission denied";
                    hint = "check read/write permissions for the current user";
                } else if (strcmp(code, "already_exists") == 0) {
                    reason = "file already exists";
                    hint = "remove the existing file first, or pick another path";
                } else if (strcmp(code, "invalid_input") == 0) {
                    reason = "invalid argument";
                    hint = "check the arguments (e.g. File.open mode must be one of r, w, a)";
                } else if (strcmp(code, "not_empty") == 0) {
                    reason = "directory is not empty";
                    hint = "remove the contents first, or use fs.remove_dir_all";
                } else if (strcmp(code, "closed") == 0) {
                    reason = "file handle is closed";
                    hint = "the handle was already closed — open it again with File.open";
                } else {
                    reason = "input/output error";
                    hint = "check disk health and available space";
                }
            }
        }
    }
    int tty;
#ifdef ZZ_OS_WINDOWS
    tty = _isatty(_fileno(stderr));
#else
    tty = isatty(fileno(stderr));
#endif
    if (verb && reason) {
        // Trim leading whitespace from detail (payloads use ": <detail>").
        const char *d = detail;
        while (*d == ' ' || *d == '\t') d++;
        if (tty) {
            fprintf(stderr, "\033[1;31merror\033[0m: cannot %s '%s': %s\n", verb, d, reason);
            fprintf(stderr, "    \033[1;36m=\033[0m \033[36mhint: %s\033[0m\n", hint);
        } else {
            fprintf(stderr, "error: cannot %s '%s': %s\n", verb, d, reason);
            fprintf(stderr, "    = hint: %s\n", hint);
        }
    } else {
        if (tty) {
            fprintf(stderr, "\033[1;31merror\033[0m: error value printed: %s\n", text);
            fprintf(stderr, "    \033[1;36m=\033[0m \033[36mhint: handle .err explicitly with match to recover instead of aborting\033[0m\n");
        } else {
            fprintf(stderr, "error: error value printed: %s\n", text);
            fprintf(stderr, "    = hint: handle .err explicitly with match to recover instead of aborting\n");
        }
    }
    fprintf(stderr, "zz: program failed\n");
    fflush(stderr);
    exit(1);
}
// =====================================================================
//  std.fs — comprehensive non-blocking filesystem
//
//  Every fallible op returns `Result<_, str>` with a unified diagnostic
//  `fs:<op>:<code>: <path>` (never raw `strerror` text), mirroring the VM
//  (`zz_stdlib/src/natives/fs/mod.rs`) byte-for-byte. `<code>` is one of
//  `not_found`, `permission_denied`, `already_exists`, `invalid_input`,
//  `not_empty`, `closed`, or `io_error`.
//
//  Non-blocking discipline: each blocking syscall first tops up the
//  executor when running on a worker thread (`zz_is_worker`), so the
//  scheduler never stalls waiting for disk. The public API stays
//  synchronous-looking — `fs.read_to_string(path)` — exactly like the VM.
// =====================================================================
#ifndef ZZ_OS_WINDOWS
#include <dirent.h>
#endif
#include <sys/stat.h>

// errno → stable code (mirrors the VM's ErrorKind mapping).
static const char *zz_fs_code(int e) {
    switch (e) {
    case ENOENT:
#ifdef ENODATA
    case ENODATA:
#endif
        return "not_found";
    case EACCES:
    case EPERM:
        return "permission_denied";
    case EEXIST:
        return "already_exists";
    case EINVAL:
    case EISDIR:
    case ENOTDIR:
        return "invalid_input";
#ifdef ENOTEMPTY
    case ENOTEMPTY:
#endif
        return "not_empty";
    default:
        return "io_error";
    }
}

// `fs:<op>:<code>: <path>` as an `.err(str)`.
static zz_value zz_fs_err1(const char *op, const char *path, int e) {
    const char *code = zz_fs_code(e);
    size_t n = strlen("fs:") + strlen(op) + 1 + strlen(code) + 2 + strlen(path) + 1;
    char *msg = (char *)malloc(n);
    if (!msg) return zz_variant_err(zz_str_static("fs:io_error"));
    snprintf(msg, n, "fs:%s:%s: %s", op, code, path);
    return zz_variant_err(zz_str_owned(msg));
}

// `fs:<op>:<code>: <src> -> <dst>` as an `.err(str)`.
static zz_value zz_fs_err2(const char *op, const char *src, const char *dst, int e) {
    const char *code = zz_fs_code(e);
    size_t n = strlen("fs:") + strlen(op) + 1 + strlen(code) + 2
        + strlen(src) + 4 + strlen(dst) + 1;
    char *msg = (char *)malloc(n);
    if (!msg) return zz_variant_err(zz_str_static("fs:io_error"));
    snprintf(msg, n, "fs:%s:%s: %s -> %s", op, code, src, dst);
    return zz_variant_err(zz_str_owned(msg));
}

// Scheduler courtesy: blocking disk I/O must never stall the executor.
// When this runs on a worker thread, park a replacement first (same
// discipline as channel/task blocking waits).
static inline void zz_fs_top_up(void) {
    if (zz_is_worker) zz_executor_top_up();
}

static const char *zz_fs_cstr(zz_value v) {
    if (v.tag != ZZ_STR || !v.s) return NULL;
    return zz_str_cptr(v.s);
}

// ── Content cache (AOT twin of the VM's `fs/cache.rs`) ────────────────
//
// Compiler-shaped workloads read each file several times per run
// (`scan_counts`, then `is_generated`, sometimes `read`). A stat-validated
// cache turns every repeat into one `stat` + a refcount bump instead of
// open/read/allocate. Entries are keyed by path and validated by
// size+mtime+ctime+ino+dev; `std.fs` mutators invalidate eagerly.
//
// Sharded chained hash, FIFO eviction per shard, 96 MiB default budget,
// 8 MiB max entry. `ZZ_FS_CACHE=0` / `ZZ_FS_CACHE_MB=<n>` configure it.

#define ZZ_FS_CACHE_SHARDS 32
#define ZZ_FS_CACHE_DEFAULT_MB 96
#define ZZ_FS_CACHE_MAX_ENTRY ((size_t)8 * 1024 * 1024)
#define ZZ_FS_CACHE_MAX_PER_SHARD 512

typedef struct zz_fs_cache_ent {
    struct zz_fs_cache_ent *prev;
    struct zz_fs_cache_ent *next;
    char *path;
    size_t path_len;
    long long size;
    long long mtime_ns;
    long long ctime_ns;
    unsigned long long dev;
    unsigned long long ino;
    zz_str *str;       // owned reference, or NULL
    zz_bytes *bytes;   // owned reference, or NULL
    int nul_known;
    int nul;
    int utf8_known;
    int utf8;
} zz_fs_cache_ent;

typedef struct {
    zz_fs_cache_ent *head;
    zz_fs_cache_ent *tail;
    size_t count;
    size_t bytes;
} zz_fs_cache_shard;

static zz_fs_cache_shard zz_fs_cache_shards[ZZ_FS_CACHE_SHARDS];
static zz_mtx_t zz_fs_cache_mu = ZZ_MTX_INIT;
static zz_once_t zz_fs_cache_once = ZZ_ONCE_INIT;
static int zz_fs_cache_state = 0;
static size_t zz_fs_cache_shard_budget =
    ((size_t)ZZ_FS_CACHE_DEFAULT_MB * 1024 * 1024) / ZZ_FS_CACHE_SHARDS;
static size_t zz_fs_cache_max_entry = ZZ_FS_CACHE_MAX_ENTRY;

static void zz_fs_cache_init(void) {
    const char *v = getenv("ZZ_FS_CACHE");
    int on = !(v != NULL && strcmp(v, "0") == 0);
    const char *mb = getenv("ZZ_FS_CACHE_MB");
    long n = ZZ_FS_CACHE_DEFAULT_MB;
    if (mb != NULL) {
        char *end = NULL;
        long v = strtol(mb, &end, 10);
        // Match the VM's `parse`: only a whole valid integer changes the
        // budget; garbage keeps the default.
        if (end != mb && *end == '\0') n = v;
    }
    if (n <= 0) { on = 0; n = 0; }
    if (n > 1048576) n = 1048576; // 1 TiB ceiling: keep the byte math in range
    size_t budget = (size_t)n * 1024u * 1024u;
    size_t shard = budget / ZZ_FS_CACHE_SHARDS;
    if (shard < 65536) shard = 65536;
    zz_fs_cache_shard_budget = shard;
    zz_fs_cache_max_entry =
        ZZ_FS_CACHE_MAX_ENTRY < budget ? ZZ_FS_CACHE_MAX_ENTRY : (budget ? budget : 1);
    zz_fs_cache_state = on ? 1 : 0;
}

static int zz_fs_cache_on(void) {
    zz_once(&zz_fs_cache_once, zz_fs_cache_init);
    return zz_fs_cache_state == 1;
}

static size_t zz_fs_cache_bucket(const char *p, size_t n) {
    uint64_t h = 0xcbf29ce484222325ULL;
    for (size_t i = 0; i < n; i++) {
        h ^= (unsigned char)p[i];
        h *= 0x100000001b3ULL;
    }
    return (size_t)(h & (ZZ_FS_CACHE_SHARDS - 1));
}

#if defined(ZZ_OS_WINDOWS)
static long long zz_fs_mtime_ns(const struct stat *st) {
    return (long long)st->st_mtime * 1000000000LL;
}
static long long zz_fs_ctime_ns(const struct stat *st) {
    return (long long)st->st_ctime * 1000000000LL;
}
static int zz_fs_is_regular(const struct stat *st) {
    return (st->st_mode & _S_IFMT) == _S_IFREG;
}
#else
static long long zz_fs_mtime_ns(const struct stat *st) {
#ifdef __APPLE__
    return (long long)st->st_mtimespec.tv_sec * 1000000000LL + st->st_mtimespec.tv_nsec;
#else
    return (long long)st->st_mtim.tv_sec * 1000000000LL + st->st_mtim.tv_nsec;
#endif
}
static long long zz_fs_ctime_ns(const struct stat *st) {
#ifdef __APPLE__
    return (long long)st->st_ctimespec.tv_sec * 1000000000LL + st->st_ctimespec.tv_nsec;
#else
    return (long long)st->st_ctim.tv_sec * 1000000000LL + st->st_ctim.tv_nsec;
#endif
}
static int zz_fs_is_regular(const struct stat *st) {
    return S_ISREG(st->st_mode);
}
#endif

static int zz_fs_fp_match(const zz_fs_cache_ent *e, const struct stat *st) {
    return e->size == (long long)st->st_size
        && e->mtime_ns == zz_fs_mtime_ns(st)
        && e->ctime_ns == zz_fs_ctime_ns(st)
        && e->dev == (unsigned long long)st->st_dev
        && e->ino == (unsigned long long)st->st_ino;
}

static int zz_fs_fp_same(const struct stat *a, const struct stat *b) {
    return a->st_size == b->st_size
        && zz_fs_mtime_ns(a) == zz_fs_mtime_ns(b)
        && zz_fs_ctime_ns(a) == zz_fs_ctime_ns(b)
        && (unsigned long long)a->st_dev == (unsigned long long)b->st_dev
        && (unsigned long long)a->st_ino == (unsigned long long)b->st_ino;
}

static void zz_fs_cache_put(const char *p, size_t n, const struct stat *st,
                            zz_str *s, zz_bytes *b);
static int zz_fs_cacheable(const char *p, size_t n, const struct stat *st);

static void zz_fs_cache_store_bytes(const char *p, size_t plen,
                                    const struct stat *before, zz_bytes *b) {
    if (b == NULL || !zz_fs_cacheable(p, plen, before)) return;
    // Whole-snapshot only: virtual files (sysfs/procfs) report a size that
    // differs from the bytes they yield, and a raced read lands here too.
    if (b->len != (size_t)before->st_size) return;
    struct stat after;
    if (stat(p, &after) != 0 || !zz_fs_fp_same(before, &after)) return;
    zz_mtx_lock(&zz_fs_cache_mu);
    zz_fs_cache_put(p, plen, before, NULL, b);
    zz_mtx_unlock(&zz_fs_cache_mu);
}

// Cacheable: regular, non-empty, bounded, and no embedded NUL in the path.
static int zz_fs_cacheable(const char *p, size_t n, const struct stat *st) {
    if (!zz_fs_cache_on()) return 0;
    if (strlen(p) != n) return 0;
    if (!zz_fs_is_regular(st)) return 0;
    if (st->st_size <= 0) return 0;
    if ((unsigned long long)st->st_size > zz_fs_cache_max_entry) return 0;
    return 1;
}

static void zz_fs_cache_free_ent(zz_fs_cache_ent *e) {
    if (e->str != NULL) {
        zz_value v = (zz_value){ZZ_STR, {.s = e->str}};
        zz_release(&v);
    }
    if (e->bytes != NULL) zz_release_bytes(e->bytes);
    free(e->path);
    free(e);
}

// Lock held.
static void zz_fs_cache_unlink(zz_fs_cache_shard *sh, zz_fs_cache_ent *e) {
    if (e->prev) e->prev->next = e->next;
    else sh->head = e->next;
    if (e->next) e->next->prev = e->prev;
    else sh->tail = e->prev;
    sh->count--;
    size_t used = e->str != NULL ? e->str->len : (e->bytes != NULL ? e->bytes->len : 0);
    if (sh->bytes >= used) sh->bytes -= used;
    else sh->bytes = 0;
    zz_fs_cache_free_ent(e);
}

// Lock held. Returns the entry for `p` or NULL.
static zz_fs_cache_ent *zz_fs_cache_find(const char *p, size_t n) {
    zz_fs_cache_shard *sh = &zz_fs_cache_shards[zz_fs_cache_bucket(p, n)];
    for (zz_fs_cache_ent *e = sh->head; e != NULL; e = e->next) {
        if (e->path_len == n && memcmp(e->path, p, n) == 0) return e;
    }
    return NULL;
}

// Lock held. Drop the oldest entries until the shard is inside budget.
static void zz_fs_cache_evict(zz_fs_cache_shard *sh) {
    while (sh->bytes > zz_fs_cache_shard_budget
           || sh->count > ZZ_FS_CACHE_MAX_PER_SHARD) {
        if (sh->tail == NULL) break;
        zz_fs_cache_unlink(sh, sh->tail);
    }
}

// Try a cache hit for `p`; `st` is the caller's fresh stat. On hit returns
// a retained `zz_str` (caller owns one reference) and check flags.
static zz_str *zz_fs_cache_take_str(const char *p, size_t n, const struct stat *st,
                                    int *nul_known, int *nul,
                                    int *utf8_known, int *utf8) {
    *nul_known = 0;
    *utf8_known = 0;
    if (!zz_fs_cacheable(p, n, st)) return NULL;
    zz_mtx_lock(&zz_fs_cache_mu);
    zz_fs_cache_ent *e = zz_fs_cache_find(p, n);
    if (e == NULL || !zz_fs_fp_match(e, st)) {
        if (e != NULL) {
            zz_fs_cache_shard *sh = &zz_fs_cache_shards[zz_fs_cache_bucket(p, n)];
            zz_fs_cache_unlink(sh, e);
        }
        zz_mtx_unlock(&zz_fs_cache_mu);
        return NULL;
    }
    if (e->str == NULL && e->bytes != NULL) {
        size_t len = e->bytes->len;
        zz_str *s = str_alloc(len);
        if (len > 0) {
            memcpy(zz_str_ptr(s), e->bytes->buf->data + e->bytes->off, len);
        }
        zz_str_ptr(s)[len] = '\0';
        s->len = len;
        e->str = s; // cache owns the initial reference
    }
    zz_str *out = e->str;
    if (out != NULL) __atomic_add_fetch(&out->refs, 1, __ATOMIC_RELAXED);
    if (e->nul_known) { *nul_known = 1; *nul = e->nul; }
    if (e->utf8_known) { *utf8_known = 1; *utf8 = e->utf8; }
    zz_mtx_unlock(&zz_fs_cache_mu);
    return out;
}

static zz_bytes *zz_fs_cache_take_bytes(const char *p, size_t n, const struct stat *st) {
    if (!zz_fs_cacheable(p, n, st)) return NULL;
    zz_mtx_lock(&zz_fs_cache_mu);
    zz_fs_cache_ent *e = zz_fs_cache_find(p, n);
    if (e == NULL || !zz_fs_fp_match(e, st)) {
        if (e != NULL) {
            zz_fs_cache_shard *sh = &zz_fs_cache_shards[zz_fs_cache_bucket(p, n)];
            zz_fs_cache_unlink(sh, e);
        }
        zz_mtx_unlock(&zz_fs_cache_mu);
        return NULL;
    }
    if (e->bytes == NULL && e->str != NULL) {
        zz_value v = zz_bytes_new((const unsigned char *)zz_str_ptr(e->str), e->str->len);
        if (v.tag != ZZ_BYTES) {
            zz_mtx_unlock(&zz_fs_cache_mu);
            return NULL;
        }
        e->bytes = v.bytes; // cache owns the initial reference
    }
    zz_bytes *out = e->bytes;
    if (out != NULL) zz_retain_bytes(out);
    zz_mtx_unlock(&zz_fs_cache_mu);
    return out;
}

// Lock held. Insert a new entry at the head, replacing any same-path entry.
static void zz_fs_cache_put(const char *p, size_t n, const struct stat *st,
                            zz_str *s, zz_bytes *b) {
    if (s == NULL && b == NULL) return;
    zz_fs_cache_shard *sh = &zz_fs_cache_shards[zz_fs_cache_bucket(p, n)];
    zz_fs_cache_ent *old = NULL;
    for (zz_fs_cache_ent *e = sh->head; e != NULL; e = e->next) {
        if (e->path_len == n && memcmp(e->path, p, n) == 0) { old = e; break; }
    }
    if (old != NULL) zz_fs_cache_unlink(sh, old);
    zz_fs_cache_ent *e = (zz_fs_cache_ent *)calloc(1, sizeof(zz_fs_cache_ent));
    if (e == NULL) return;
    e->path = (char *)malloc(n + 1);
    if (e->path == NULL) { free(e); return; }
    memcpy(e->path, p, n);
    e->path[n] = '\0';
    e->path_len = n;
    e->size = (long long)st->st_size;
    e->mtime_ns = zz_fs_mtime_ns(st);
    e->ctime_ns = zz_fs_ctime_ns(st);
    e->dev = (unsigned long long)st->st_dev;
    e->ino = (unsigned long long)st->st_ino;
    e->str = s;
    e->bytes = b;
    if (s != NULL) __atomic_add_fetch(&s->refs, 1, __ATOMIC_RELAXED);
    if (b != NULL) zz_retain_bytes(b);
    e->next = sh->head;
    if (sh->head) sh->head->prev = e;
    sh->head = e;
    if (sh->tail == NULL) sh->tail = e;
    sh->count++;
    sh->bytes += s != NULL ? s->len : (b != NULL ? b->len : 0);
    zz_fs_cache_evict(sh);
}

// Lock held. Memoize NUL/UTF-8 checks for an existing entry.
static void zz_fs_cache_note_locked(const char *p, size_t n,
                                    int nul_known, int nul,
                                    int utf8_known, int utf8) {
    zz_fs_cache_ent *e = zz_fs_cache_find(p, n);
    if (e == NULL) return;
    if (nul_known && !e->nul_known) { e->nul_known = 1; e->nul = nul; }
    if (utf8_known && !e->utf8_known) { e->utf8_known = 1; e->utf8 = utf8; }
}

static void zz_fs_cache_note(const char *p, size_t n,
                             int nul_known, int nul,
                             int utf8_known, int utf8) {
    if (!zz_fs_cache_on() || strlen(p) != n) return;
    zz_mtx_lock(&zz_fs_cache_mu);
    zz_fs_cache_note_locked(p, n, nul_known, nul, utf8_known, utf8);
    zz_mtx_unlock(&zz_fs_cache_mu);
}

static void zz_fs_cache_remove_n(const char *p, size_t n) {
    if (!zz_fs_cache_on() || p == NULL) return;
    zz_mtx_lock(&zz_fs_cache_mu);
    zz_fs_cache_ent *e = zz_fs_cache_find(p, n);
    if (e != NULL) {
        zz_fs_cache_unlink(&zz_fs_cache_shards[zz_fs_cache_bucket(p, n)], e);
    }
    zz_mtx_unlock(&zz_fs_cache_mu);
}

static void zz_fs_cache_invalidate_n(const char *p, size_t n) {
    if (!zz_fs_cache_on() || p == NULL) return;
    zz_mtx_lock(&zz_fs_cache_mu);
    for (size_t i = 0; i < ZZ_FS_CACHE_SHARDS; i++) {
        zz_fs_cache_ent *e = zz_fs_cache_shards[i].head;
        while (e != NULL) {
            zz_fs_cache_ent *next = e->next;
            if (e->path_len == n && memcmp(e->path, p, n) == 0) {
                zz_fs_cache_unlink(&zz_fs_cache_shards[i], e);
            }
            e = next;
        }
    }
    zz_mtx_unlock(&zz_fs_cache_mu);
}

static void zz_fs_cache_invalidate(const char *p) {
    if (p != NULL) zz_fs_cache_invalidate_n(p, strlen(p));
}

static void zz_fs_cache_invalidate_value(zz_value path) {
    if (path.tag == ZZ_STR && path.s != NULL) {
        zz_fs_cache_invalidate_n(zz_str_ptr(path.s), path.s->len);
    }
}

static void zz_fs_cache_invalidate_prefix(const char *p) {
    if (!zz_fs_cache_on() || p == NULL) return;
    size_t n = strlen(p);
    if (n == 0) return;
    while (n > 1 && (p[n - 1] == '/' || p[n - 1] == '\\')) n--;
    zz_mtx_lock(&zz_fs_cache_mu);
    for (size_t i = 0; i < ZZ_FS_CACHE_SHARDS; i++) {
        zz_fs_cache_ent *e = zz_fs_cache_shards[i].head;
        while (e != NULL) {
            zz_fs_cache_ent *next = e->next;
            int match = e->path_len == n && memcmp(e->path, p, n) == 0;
            if (!match && n == 1 && p[0] == '/') match = 1;
            if (!match && e->path_len > n && memcmp(e->path, p, n) == 0
                && (e->path[n] == '/' || e->path[n] == '\\')) {
                match = 1;
            }
            if (match) zz_fs_cache_unlink(&zz_fs_cache_shards[i], e);
            e = next;
        }
    }
    zz_mtx_unlock(&zz_fs_cache_mu);
}

// Read a file into a `zz_str`, using the cache when possible. `*e_out` is
// set on failure (0 = success). Check flags describe which NUL/UTF-8
// answers are already memoized; callers compute and memoize the rest.
static zz_str *zz_fs_load_str(const char *p, size_t plen, int *e_out,
                              int *nul_known, int *nul,
                              int *utf8_known, int *utf8) {
    *e_out = 0;
    *nul_known = 0;
    *nul = 0;
    *utf8_known = 0;
    *utf8 = 0;
    // An embedded NUL can never name the file the caller asked for; Rust's
    // `File::open` rejects it, so do not read the truncated prefix.
    if (strlen(p) != plen) { *e_out = EINVAL; return NULL; }

    // Probe first: a cache hit is a single `stat`, so do not spawn a
    // replacement worker for it. Only the miss path below does real I/O.
    struct stat before;
    if (stat(p, &before) != 0) {
        zz_fs_cache_remove_n(p, plen);
        *e_out = errno;
        return NULL;
    }
    if (S_ISDIR(before.st_mode)) {
        zz_fs_cache_remove_n(p, plen);
        *e_out = EIO;
        return NULL;
    }
    // A file that stopped being cacheable (truncated to empty, replaced by
    // a pipe, grown past the cap) must not leave an old entry behind.
    if (!zz_fs_cacheable(p, plen, &before)) zz_fs_cache_remove_n(p, plen);

    zz_str *hit = zz_fs_cache_take_str(p, plen, &before,
                                       nul_known, nul, utf8_known, utf8);
    if (hit != NULL) return hit;

    zz_fs_top_up();
    FILE *f = fopen(p, "rb");
    if (!f) { *e_out = errno; return NULL; }
    long sz = 0;
    if (fseek(f, 0, SEEK_END) == 0) sz = ftell(f);
    if (sz < 0) sz = 0;
    fseek(f, 0, SEEK_SET);
    zz_str *out;
    size_t n;
    if (sz > 0) {
        out = str_alloc((size_t)sz);
        n = fread(zz_str_ptr(out), 1, (size_t)sz, f);
        int ferr = ferror(f);
        int e = errno;
        fclose(f);
        if (ferr) {
            zz_value leak = (zz_value){ZZ_STR, {.s = out}};
            zz_release(&leak);
            *e_out = e ? e : EIO;
            return NULL;
        }
    } else {
        // Pipes / procfs / sysfs / empty files: grow to EOF.
        size_t cap = 65536;
        unsigned char *buf = (unsigned char *)malloc(cap);
        if (!buf) { fclose(f); *e_out = ENOMEM; return NULL; }
        n = 0;
        size_t got;
        while ((got = fread(buf + n, 1, cap - n, f)) > 0) {
            n += got;
            if (n == cap) {
                size_t ncap = cap * 2;
                unsigned char *nbuf = (unsigned char *)realloc(buf, ncap);
                if (nbuf == NULL) {
                    free(buf);
                    fclose(f);
                    *e_out = ENOMEM;
                    return NULL;
                }
                buf = nbuf;
                cap = ncap;
            }
        }
        int ferr = ferror(f);
        int e = errno;
        fclose(f);
        if (ferr) {
            free(buf);
            *e_out = e ? e : EIO;
            return NULL;
        }
        out = str_alloc(n);
        if (n > 0) memcpy(zz_str_ptr(out), buf, n);
        free(buf);
    }
    zz_str_ptr(out)[n] = '\0';
    out->len = n;

    // Cache only a whole snapshot whose metadata is unchanged across the
    // read (skip torn reads and virtual files with a fake st_size).
    if (n == (size_t)before.st_size && zz_fs_cacheable(p, plen, &before)) {
        struct stat after;
        if (stat(p, &after) == 0 && zz_fs_fp_same(&before, &after)) {
            zz_mtx_lock(&zz_fs_cache_mu);
            zz_fs_cache_put(p, plen, &before, out, NULL);
            zz_mtx_unlock(&zz_fs_cache_mu);
        }
    }
    return out;
}

// fs.read_to_string(path) → Result<str>
zz_value zz_fs_read(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    size_t plen = path.s != NULL ? path.s->len : strlen(p);
    int e = 0, nul_known = 0, nul = 0, utf8_known = 0, utf8 = 0;
    zz_str *out = zz_fs_load_str(p, plen, &e, &nul_known, &nul,
                                 &utf8_known, &utf8);
    if (out == NULL) return zz_fs_err1("read", p, e ? e : EIO);
    // Strict UTF-8 like the VM (`std::fs::read_to_string` rejects invalid
    // UTF-8; programs branch on read success for binary detection, #277).
    // EINVAL maps to `invalid_input`, matching the VM's InvalidData.
    if (!utf8_known) {
        utf8 = zz_utf8_valid((const unsigned char *)zz_str_ptr(out), out->len);
        zz_fs_cache_note(p, plen, 0, 0, 1, utf8);
    }
    if (!utf8) {
        zz_value gone = (zz_value){ZZ_STR, {.s = out}};
        zz_release(&gone);
        return zz_fs_err1("read", p, EINVAL);
    }
    return zz_variant_ok((zz_value){ZZ_STR, {.s = out}});
}

// fs.scan_counts(path, markers, bstart, bend, nested, whole) →
// Result<[lines, code, comments, blanks, binary]>: fused read +
// binary-sniff + line classification in one call (one native crossing
// per file instead of read + NUL check + classify). `binary` is 1 when
// a NUL byte is present (counts zeroed, caller skips — mirrors the
// read_to_string + has_nul + classify composition). Missing/unreadable
// files and invalid UTF-8 are `.err` (`fs:scan_counts:<code>: <path>`,
// same codes as `read_to_string`).
zz_value zz_fs_scan_counts(
    zz_value path,
    zz_value markers,
    zz_value bstart,
    zz_value bend,
    zz_value nested,
    zz_value whole,
    int *err
) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    // A NUL inside the path can never name a file: Rust's `std::fs::read`
    // rejects it with `InvalidInput`, so report `invalid_input` here too
    // instead of opening the truncated prefix (never stale, never surprising).
    if (path.s && strlen(p) != path.s->len) {
        return zz_fs_err1("scan_counts", p, EINVAL);
    }
    // Directories are rejected by the loader before any read (`ftell` on a
    // directory stream reports garbage sizes on some libcs).
    int e = 0, nul_known = 0, nul = 0, utf8_known = 0, utf8 = 0;
    zz_str *out = zz_fs_load_str(p, path.s != NULL ? path.s->len : strlen(p),
                                 &e, &nul_known, &nul, &utf8_known, &utf8);
    if (out == NULL) return zz_fs_err1("scan_counts", p, e ? e : EIO);
    size_t n = out->len;
    const unsigned char *d = (const unsigned char *)zz_str_ptr(out);
    // NUL is valid UTF-8 but marks binary (same skip as `has_nul`). Both
    // checks are memoized in the content cache, so the second call after
    // `read`/`is_generated` is O(1) in file size.
    if (!nul_known) {
        nul = memchr(d, 0, n) != NULL;
        zz_fs_cache_note(p, path.s != NULL ? path.s->len : strlen(p),
                         1, nul, 0, 0);
    }
    if (nul) {
        zz_value gone = (zz_value){ZZ_STR, {.s = out}};
        zz_release(&gone);
        int sub_err = 0;
        zz_value arr = zz_array_new();
        zz_vec_append(arr, (zz_value){ZZ_INT, {.i = 0}}, &sub_err);
        zz_vec_append(arr, (zz_value){ZZ_INT, {.i = 0}}, &sub_err);
        zz_vec_append(arr, (zz_value){ZZ_INT, {.i = 0}}, &sub_err);
        zz_vec_append(arr, (zz_value){ZZ_INT, {.i = 0}}, &sub_err);
        zz_vec_append(arr, (zz_value){ZZ_INT, {.i = 1}}, &sub_err);
        return zz_variant_ok(arr);
    }
    // Strict UTF-8 like `read_to_string`: non-UTF8 is unreadable
    // (EINVAL maps to `invalid_input`, matching the VM's InvalidData).
    if (!utf8_known) {
        utf8 = zz_utf8_valid(d, n);
        zz_fs_cache_note(p, path.s != NULL ? path.s->len : strlen(p),
                         0, 0, 1, utf8);
    }
    if (!utf8) {
        zz_value gone = (zz_value){ZZ_STR, {.s = out}};
        zz_release(&gone);
        return zz_fs_err1("scan_counts", p, EINVAL);
    }
    zz_value text = (zz_value){ZZ_STR, {.s = out}};
    int sub_err = 0;
    zz_value arr = zz_str_classify(text, markers, bstart, bend, nested, whole, &sub_err);
    zz_release(&text);
    zz_vec_append(arr, (zz_value){ZZ_INT, {.i = 0}}, &sub_err);
    return zz_variant_ok(arr);
}

// Generated-content thresholds (mirror zcc's walker.is_generated_content,
// the spec): minified gate fires only on tiny files, header scan covers
// at most the first lines.
#define ZZ_GEN_MIN_LINE 2000
#define ZZ_GEN_TINY_LINES 3
#define ZZ_GEN_HEAD_LINES 5

static unsigned char gen_lower_byte(unsigned char c) {
    return (c >= 'A' && c <= 'Z') ? (unsigned char)(c + 32) : c;
}

// Char count of valid UTF-8 (continuation bytes skipped).
static size_t gen_char_count(const unsigned char *d, size_t n) {
    size_t c = 0;
    for (size_t i = 0; i < n; i++) {
        if ((d[i] & 0xC0) != 0x80) c++;
    }
    return c;
}

// fs.is_generated(path, markers) → Result<bool>: whole-file
// generated-content heuristic in one call (minified tiny files,
// case-insensitive header markers in the first lines). Unreadable
// files are `.err` (`fs:is_generated:<code>: <path>`, same codes as
// `read_to_string`); NUL bytes and invalid UTF-8 report `false`
// (callers check those via `scan_counts` first; deterministic here).
// Byte-exact port of zcc's `walker.is_generated_content`, including
// split_lines artifact-drop and char-count longest lines. Markers
// match ASCII-lowercased: exact for ASCII-only marker sets (non-ASCII
// bytes never equal ASCII marker bytes, and no casing pair unfolds a
// non-ASCII char into marker-continuing ASCII — pinned by fixture).
zz_value zz_fs_is_generated(zz_value path, zz_value markers, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    if (path.s && strlen(p) != path.s->len) {
        return zz_fs_err1("is_generated", p, EINVAL);
    }
    size_t plen = path.s != NULL ? path.s->len : strlen(p);
    int e = 0, nul_known = 0, nul = 0, utf8_known = 0, utf8 = 0;
    zz_str *out = zz_fs_load_str(p, plen, &e, &nul_known, &nul,
                                 &utf8_known, &utf8);
    if (out == NULL) return zz_fs_err1("is_generated", p, e ? e : EIO);
    size_t n = out->len;
    const unsigned char *buf = (const unsigned char *)zz_str_ptr(out);
    if (!nul_known) {
        nul = memchr(buf, 0, n) != NULL;
        zz_fs_cache_note(p, plen, 1, nul, 0, 0);
    }
    // NUL / invalid UTF-8 / empty all report false (see above). Skip the
    // UTF-8 scan for binary files: the original short-circuited on NUL,
    // and validating a large binary here would only burn CPU.
    int generated = 0;
    if (n > 0 && !nul) {
        if (!utf8_known) {
            utf8 = zz_utf8_valid(buf, n);
            zz_fs_cache_note(p, plen, 0, 0, 1, utf8);
        }
    } else {
        utf8 = 0;
    }
    if (utf8) {
        // Line ends walked once (head gate needs at most 5).
        size_t eols[ZZ_GEN_HEAD_LINES];
        size_t neols = 0;
        size_t pos = 0;
        while (neols < ZZ_GEN_HEAD_LINES && pos < n) {
            unsigned char *hit = memchr(buf + pos, '\n', n - pos);
            if (!hit) break;
            eols[neols++] = (size_t)(hit - buf);
            pos = (size_t)(hit - buf) + 1;
        }
        // Total lines with artifact-drop: trailing newline adds no line.
        // Fewer than 5 newlines means the tail was seen, so the count
        // is exact; 5 found guarantees more than tiny either way.
        size_t total = 0;
        int tiny = 0;
        if (neols < ZZ_GEN_HEAD_LINES) {
            total = neols + ((n > 0 && buf[n - 1] == '\n') ? 0 : 1);
            tiny = 1;
        }
        if (tiny && total <= ZZ_GEN_TINY_LINES) {
            size_t longest = 0;
            size_t prev = 0;
            for (size_t k = 0; k < neols; k++) {
                size_t c = gen_char_count(buf + prev, eols[k] - prev);
                if (c > longest) longest = c;
                prev = eols[k] + 1;
            }
            size_t c = gen_char_count(buf + prev, n - prev);
            if (c > longest) longest = c;
            if (longest > ZZ_GEN_MIN_LINE) generated = 1;
            // Tiny file: the head below covers all of its lines.
        }
        if (!generated) {
            size_t head_end = (neols == ZZ_GEN_HEAD_LINES) ? eols[ZZ_GEN_HEAD_LINES - 1] + 1 : n;
            // Lowercase a private copy: the buffer is shared with the
            // content cache and must stay immutable.
            unsigned char *low = (unsigned char *)malloc(head_end ? head_end : 1);
            if (low != NULL) {
                for (size_t i = 0; i < head_end; i++) low[i] = gen_lower_byte(buf[i]);
                size_t nm = 0;
                const char *mbuf[32];
                size_t mlen[32];
                if (markers.tag == ZZ_ARRAY) {
                    for (size_t i = 0; i < markers.arr->len && nm < 32; i++) {
                        zz_value v = markers.arr->items[i];
                        if (v.tag == ZZ_STR) {
                            mbuf[nm] = zz_str_ptr(v.s);
                            mlen[nm] = v.s->len;
                            nm++;
                        }
                    }
                }
                for (size_t k = 0; k < nm && !generated; k++) {
                    if (mlen[k] == 0) continue;
                    if (zz_memmem(low, head_end, mbuf[k], mlen[k]) != NULL) generated = 1;
                }
                free(low);
            }
        }
    }
    zz_value gone = (zz_value){ZZ_STR, {.s = out}};
    zz_release(&gone);
    return zz_variant_ok((zz_value){ZZ_BOOL, {.b = generated != 0}});
}

// fs.read_bytes(path) → Result<bytes> (contiguous buffer, ~1x RSS).
zz_value zz_fs_read_bytes(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    size_t plen = path.s != NULL ? path.s->len : strlen(p);
    if (strlen(p) != plen) return zz_fs_err1("read_bytes", p, EINVAL);
    // One stat feeds both the directory rejection (a directory stream's
    // `ftell` reports garbage sizes on some libcs) and the cache probe.
    // A hit stays on the caller's thread; only a miss parks a replacement
    // before the blocking open/read below.
    struct stat before;
    int have_stat = stat(p, &before) == 0;
    if (have_stat && S_ISDIR(before.st_mode)) {
        zz_fs_cache_remove_n(p, plen);
        return zz_fs_err1("read_bytes", p, EIO);
    }
    if (!have_stat || !zz_fs_cacheable(p, plen, &before)) {
        zz_fs_cache_remove_n(p, plen);
    }
    zz_bytes *hit = have_stat ? zz_fs_cache_take_bytes(p, plen, &before) : NULL;
    if (hit != NULL) return zz_variant_ok((zz_value){ZZ_BYTES, {.bytes = hit}});
    zz_fs_top_up();
    FILE *f = fopen(p, "rb");
    if (!f) return zz_fs_err1("read_bytes", p, errno);
    fseek(f, 0, SEEK_END);
    long sz = ftell(f);
    fseek(f, 0, SEEK_SET);
    if (sz < 0) sz = 0;
    if (sz > 0) {
        // Regular files: read straight into the bytes store — one
        // allocation, zero copies (~1x RSS).
        zz_bytes_buf *store = zz_bytes_buf_new((size_t)sz);
        if (!store) {
            fclose(f);
            return zz_fs_err1("read_bytes", p, ENOMEM);
        }
        size_t n = fread(store->data, 1, (size_t)sz, f);
        int ferr = ferror(f);
        fclose(f);
        if (ferr) {
            if (__atomic_sub_fetch(&store->refs, 1, __ATOMIC_ACQ_REL) == 0) free(store);
            return zz_fs_err1("read_bytes", p, EIO);
        }
        // Short reads (races/truncation) shrink the window, not the store.
        zz_value out = zz_bytes_wrap(store, 0, n);
        if (have_stat && out.tag == ZZ_BYTES) {
            zz_fs_cache_store_bytes(p, plen, &before, out.bytes);
        }
        return zz_variant_ok(out);
    } else {
        // Pipes / procfs / sysfs report size 0: grow to EOF (same shape
        // as the old chunked reader, then one shrink).
        size_t cap = 65536;
        zz_bytes_buf *store = zz_bytes_buf_new(cap);
        if (!store) {
            fclose(f);
            return zz_fs_err1("read_bytes", p, ENOMEM);
        }
        size_t n = 0;
        size_t got;
        int ferr = 0;
        while ((got = fread(store->data + n, 1, cap - n, f)) > 0) {
            n += got;
            if (n == cap) {
                size_t ncap = cap * 2;
                zz_bytes_buf *ns =
                    (zz_bytes_buf *)realloc(store, sizeof(zz_bytes_buf) + ncap);
                if (!ns) {
                    if (__atomic_sub_fetch(&store->refs, 1, __ATOMIC_ACQ_REL) == 0) {
                        free(store);
                    }
                    fclose(f);
                    return zz_fs_err1("read_bytes", p, ENOMEM);
                }
                store = ns;
                store->len = ncap;
                cap = ncap;
            }
        }
        ferr = ferror(f);
        fclose(f);
        if (ferr) {
            if (__atomic_sub_fetch(&store->refs, 1, __ATOMIC_ACQ_REL) == 0) free(store);
            return zz_fs_err1("read_bytes", p, EIO);
        }
        zz_value out = zz_bytes_wrap(store, 0, n);
        if (have_stat && out.tag == ZZ_BYTES) {
            zz_fs_cache_store_bytes(p, plen, &before, out.bytes);
        }
        return zz_variant_ok(out);
    }
}

// fs.write(path, data) → Result<unit>
zz_value zz_fs_write(zz_value path, zz_value data, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    const char *d = zz_fs_cstr(data);
    if (!p || data.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    zz_fs_cache_invalidate_value(path);
    zz_fs_top_up();
    FILE *f = fopen(p, "wb");
    if (!f) return zz_fs_err1("write", p, errno);
    size_t w = fwrite(d, 1, data.s->len, f);
    int close_ok = (fclose(f) == 0);
    if (w != data.s->len || !close_ok) return zz_fs_err1("write", p, EIO);
    return zz_variant_ok(zz_unit());
}

// fs.append(path, data) → Result<unit>
zz_value zz_fs_append(zz_value path, zz_value data, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    const char *d = zz_fs_cstr(data);
    if (!p || data.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    zz_fs_cache_invalidate_value(path);
    zz_fs_top_up();
    FILE *f = fopen(p, "ab");
    if (!f) return zz_fs_err1("append", p, errno);
    size_t w = fwrite(d, 1, data.s->len, f);
    int close_ok = (fclose(f) == 0);
    if (w != data.s->len || !close_ok) return zz_fs_err1("append", p, EIO);
    return zz_variant_ok(zz_unit());
}

// fs.copy(src, dst) → Result<unit>
zz_value zz_fs_copy(zz_value src, zz_value dst, int *err) {
    (void)err;
    const char *s = zz_fs_cstr(src);
    const char *d = zz_fs_cstr(dst);
    if (!s || !d) { *err = 1; return zz_unit(); }
    zz_fs_cache_invalidate_value(dst);
    zz_fs_top_up();
    FILE *in = fopen(s, "rb");
    if (!in) return zz_fs_err2("copy", s, d, errno);
    FILE *out = fopen(d, "wb");
    if (!out) {
        int e = errno;
        fclose(in);
        return zz_fs_err2("copy", s, d, e);
    }
    char buf[65536];
    size_t n;
    int rwerr = 0;
    while ((n = fread(buf, 1, sizeof buf, in)) > 0) {
        if (fwrite(buf, 1, n, out) != n) { rwerr = EIO; break; }
    }
    if (!rwerr && ferror(in)) rwerr = EIO;
    fclose(in);
    if (fclose(out) != 0 && !rwerr) rwerr = EIO;
    if (rwerr) return zz_fs_err2("copy", s, d, rwerr);
    return zz_variant_ok(zz_unit());
}

// fs.move(src, dst) → Result<unit>
#ifdef ZZ_OS_WINDOWS
// Win32 error codes → the errno values `zz_fs_code` classifies.
static int zz_fs_winerr(DWORD e) {
    switch (e) {
    case ERROR_FILE_NOT_FOUND:
    case ERROR_PATH_NOT_FOUND:
        return ENOENT;
    case ERROR_ACCESS_DENIED:
        return EACCES;
    case ERROR_ALREADY_EXISTS:
    case ERROR_FILE_EXISTS:
        return EEXIST;
#ifdef ENOTEMPTY
    case ERROR_DIR_NOT_EMPTY:
        return ENOTEMPTY;
#endif
    case ERROR_DIRECTORY:
        return ENOTDIR;
    case ERROR_INVALID_NAME:
    case ERROR_INVALID_PARAMETER:
        return EINVAL;
    default:
        return EIO;
    }
}
#endif

zz_value zz_fs_move(zz_value src, zz_value dst, int *err) {
    (void)err;
    const char *s = zz_fs_cstr(src);
    const char *d = zz_fs_cstr(dst);
    if (!s || !d) { *err = 1; return zz_unit(); }
    zz_fs_cache_invalidate_value(src);
    zz_fs_cache_invalidate_value(dst);
    zz_fs_top_up();
#ifdef ZZ_OS_WINDOWS
    if (!MoveFileExA(s, d, MOVEFILE_REPLACE_EXISTING)) {
        return zz_fs_err2("move", s, d, zz_fs_winerr(GetLastError()));
    }
#else
    if (rename(s, d) != 0) return zz_fs_err2("move", s, d, errno);
#endif
    return zz_variant_ok(zz_unit());
}

// fs.exists(path) → bool (stat-based: true for files AND dirs).
zz_value zz_fs_exists(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) return (zz_value){ZZ_BOOL, {.b = false}};
    struct stat st;
    return (zz_value){ZZ_BOOL, {.b = stat(p, &st) == 0}};
}

// fs.is_file(path) → bool
zz_value zz_fs_is_file(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) return (zz_value){ZZ_BOOL, {.b = false}};
    struct stat st;
    if (stat(p, &st) != 0) return (zz_value){ZZ_BOOL, {.b = false}};
#ifdef ZZ_OS_WINDOWS
    return (zz_value){ZZ_BOOL, {.b = (st.st_mode & _S_IFMT) == _S_IFREG}};
#else
    return (zz_value){ZZ_BOOL, {.b = S_ISREG(st.st_mode)}};
#endif
}

// fs.is_dir(path) → bool
zz_value zz_fs_is_dir(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) return (zz_value){ZZ_BOOL, {.b = false}};
    struct stat st;
    if (stat(p, &st) != 0) return (zz_value){ZZ_BOOL, {.b = false}};
#ifdef ZZ_OS_WINDOWS
    return (zz_value){ZZ_BOOL, {.b = (st.st_mode & _S_IFMT) == _S_IFDIR}};
#else
    return (zz_value){ZZ_BOOL, {.b = S_ISDIR(st.st_mode)}};
#endif
}

// fs.remove(path) → Result<unit>
zz_value zz_fs_remove(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_fs_cache_invalidate_value(path);
    zz_fs_top_up();
    if (remove(p) != 0) return zz_fs_err1("remove_file", p, errno);
    return zz_variant_ok(zz_unit());
}

// fs.mkdir(path) → Result<unit>
zz_value zz_fs_mkdir(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_fs_cache_invalidate_value(path);
    zz_fs_top_up();
#ifdef ZZ_OS_WINDOWS
    int r = _mkdir(p);
#else
    int r = mkdir(p, 0755);
#endif
    if (r != 0) return zz_fs_err1("mkdir", p, errno);
    return zz_variant_ok(zz_unit());
}

// fs.mkdir_all(path) → Result<unit> (recursive, EEXIST-tolerant).
zz_value zz_fs_mkdir_all(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_fs_cache_invalidate_value(path);
    zz_fs_top_up();
    // Walk components, creating each level. Absolute + relative paths.
    size_t len = strlen(p);
    char *tmp = (char *)malloc(len + 1);
    if (!tmp) return zz_fs_err1("mkdir_all", p, ENOMEM);
    memcpy(tmp, p, len + 1);
    for (size_t i = 0; i <= len; i++) {
        if (tmp[i] == '/' || tmp[i] == '\\' || tmp[i] == '\0') {
            char save = tmp[i];
            // Skip leading separators and `.` (never mkdir "" or ".").
            int is_edge = (i == 0);
            tmp[i] = '\0';
            if (!is_edge && strlen(tmp) > 0 && strcmp(tmp, ".") != 0) {
#ifdef ZZ_OS_WINDOWS
                if (_mkdir(tmp) != 0 && errno != EEXIST) {
#else
                if (mkdir(tmp, 0755) != 0 && errno != EEXIST) {
#endif
                    int e = errno;
                    // A non-directory at this prefix is a hard error even
                    // when some other errno claims success.
                    struct stat st;
                    if (stat(tmp, &st) != 0
#ifdef ZZ_OS_WINDOWS
                        || (st.st_mode & _S_IFMT) != _S_IFDIR) {
#else
                        || !S_ISDIR(st.st_mode)) {
#endif
                        tmp[i] = save;
                        zz_value r = zz_fs_err1("mkdir_all", p, e);
                        free(tmp);
                        return r;
                    }
                }
            }
            tmp[i] = save;
        }
    }
    free(tmp);
    return zz_variant_ok(zz_unit());
}

// Comparator shared by fs.read_dir, fs.walk_dir, and zz_vfs_read_dir_at:
// bytewise strcmp order, matching the VM's dict/object ordering.
static int zz_vfs_str_cmp(const void *a, const void *b);

// Collect sorted entry names (no `.`/`..`). Returns NULL on error with
// errno preserved; `*n_out` holds the count.
static char **zz_fs_list_names(const char *p, size_t *n_out) {
    *n_out = 0;
#ifdef ZZ_OS_WINDOWS
    size_t plen = strlen(p);
    char *pat = (char *)malloc(plen + 3);
    if (!pat) return NULL;
    memcpy(pat, p, plen);
    pat[plen] = '\\';
    pat[plen + 1] = '*';
    pat[plen + 2] = '\0';
    WIN32_FIND_DATAA fd;
    HANDLE h = FindFirstFileA(pat, &fd);
    free(pat);
    if (h == INVALID_HANDLE_VALUE) return NULL;
    size_t cap = 16, n = 0;
    char **names = (char **)malloc(cap * sizeof(char *));
    if (!names) { FindClose(h); return NULL; }
    do {
        if (strcmp(fd.cFileName, ".") == 0 || strcmp(fd.cFileName, "..") == 0) continue;
        if (n == cap) {
            cap *= 2;
            char **nb = (char **)realloc(names, cap * sizeof(char *));
            if (!nb) break;
            names = nb;
        }
        names[n++] = copy_cstr(fd.cFileName, strlen(fd.cFileName));
    } while (FindNextFileA(h, &fd));
    FindClose(h);
#else
    DIR *d = opendir(p);
    if (!d) return NULL;
    size_t cap = 16, n = 0;
    char **names = (char **)malloc(cap * sizeof(char *));
    if (!names) { closedir(d); return NULL; }
    struct dirent *e;
    while ((e = readdir(d)) != NULL) {
        if (strcmp(e->d_name, ".") == 0 || strcmp(e->d_name, "..") == 0) continue;
        if (n == cap) {
            cap *= 2;
            char **nb = (char **)realloc(names, cap * sizeof(char *));
            if (!nb) break;
            names = nb;
        }
        names[n++] = copy_cstr(e->d_name, strlen(e->d_name));
    }
    closedir(d);
#endif
    // qsort (O(n log n) instead of insertion sort O(n²)); paths are
    // unique so instability is fine. strcmp order matches the VM.
    qsort(names, n, sizeof(char *), zz_vfs_str_cmp);
    *n_out = n;
    return names;
}

// fs.read_dir(path) → Result<[str]> (sorted basenames).
zz_value zz_fs_read_dir(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_fs_top_up();
    size_t n = 0;
    char **names = zz_fs_list_names(p, &n);
    if (!names && errno != 0) {
        // Distinguish "not a directory" from generic I/O errors while
        // keeping the unified code shape.
        struct stat st;
        if (stat(p, &st) != 0) return zz_fs_err1("read_dir", p, errno);
#ifdef ZZ_OS_WINDOWS
        if ((st.st_mode & _S_IFMT) != _S_IFDIR) return zz_fs_err1("read_dir", p, ENOTDIR);
#else
        if (!S_ISDIR(st.st_mode)) return zz_fs_err1("read_dir", p, ENOTDIR);
#endif
        return zz_fs_err1("read_dir", p, EIO);
    }
    zz_value out = zz_array_new();
    for (size_t i = 0; i < n; i++) {
        zz_array_push(out.arr, zz_str_new(names[i], strlen(names[i])));
        free(names[i]);
    }
    free(names);
    return zz_variant_ok(out);
}

// Legacy alias: fs.readdir → read_dir.
zz_value zz_fs_readdir(zz_value path, int *err) {
    return zz_fs_read_dir(path, err);
}

// Recursive remove helper. Returns 0 or an errno.
static int zz_fs_rm_recursive(const char *p) {
#ifdef ZZ_OS_WINDOWS
    DWORD attrs = GetFileAttributesA(p);
    if (attrs == INVALID_FILE_ATTRIBUTES) return ENOENT;
    if (!(attrs & FILE_ATTRIBUTE_DIRECTORY)) {
        return DeleteFileA(p) ? 0 : EACCES;
    }
    size_t plen = strlen(p);
    char *pat = (char *)malloc(plen + 3);
    if (!pat) return ENOMEM;
    memcpy(pat, p, plen);
    pat[plen] = '\\';
    pat[plen + 1] = '*';
    pat[plen + 2] = '\0';
    WIN32_FIND_DATAA fd;
    HANDLE h = FindFirstFileA(pat, &fd);
    free(pat);
    int rc = 0;
    if (h != INVALID_HANDLE_VALUE) {
        do {
            if (strcmp(fd.cFileName, ".") == 0 || strcmp(fd.cFileName, "..") == 0) continue;
            size_t cl = strlen(p) + 1 + strlen(fd.cFileName) + 1;
            char *child = (char *)malloc(cl);
            if (!child) { rc = ENOMEM; break; }
            snprintf(child, cl, "%s\\%s", p, fd.cFileName);
            rc = zz_fs_rm_recursive(child);
            free(child);
            if (rc) break;
        } while (FindNextFileA(h, &fd));
        FindClose(h);
    }
    if (!rc && !RemoveDirectoryA(p)) rc = EACCES;
    return rc;
#else
    struct stat st;
    if (lstat(p, &st) != 0) return errno;
    if (!S_ISDIR(st.st_mode)) {
        return unlink(p) == 0 ? 0 : errno;
    }
    DIR *d = opendir(p);
    if (!d) return errno;
    int rc = 0;
    struct dirent *e;
    while ((e = readdir(d)) != NULL) {
        if (strcmp(e->d_name, ".") == 0 || strcmp(e->d_name, "..") == 0) continue;
        size_t cl = strlen(p) + 1 + strlen(e->d_name) + 1;
        char *child = (char *)malloc(cl);
        if (!child) { rc = ENOMEM; break; }
        snprintf(child, cl, "%s/%s", p, e->d_name);
        rc = zz_fs_rm_recursive(child);
        free(child);
        if (rc) break;
    }
    closedir(d);
    if (!rc && rmdir(p) != 0) rc = errno;
    return rc;
#endif
}

// fs.remove_dir_all(path) → Result<unit>
zz_value zz_fs_remove_dir_all(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_fs_cache_invalidate_prefix(p);
    zz_fs_top_up();
    int rc = zz_fs_rm_recursive(p);
    if (rc != 0) return zz_fs_err1("remove_dir_all", p, rc);
    return zz_variant_ok(zz_unit());
}

// Recursive walk helper: appends full paths (files AND dirs, no root
// itself) to `out` (a C array with cap tracking).
static int zz_fs_walk_into(const char *dir, char ***out, size_t *len, size_t *cap) {
    size_t n = 0;
    char **names = zz_fs_list_names(dir, &n);
    if (!names) return errno != 0 ? errno : EIO;
    int rc = 0;
    for (size_t i = 0; i < n && !rc; i++) {
        size_t cl;
#ifdef ZZ_OS_WINDOWS
        cl = strlen(dir) + 1 + strlen(names[i]) + 1;
#else
        cl = strlen(dir) + 1 + strlen(names[i]) + 1;
#endif
        char *child = (char *)malloc(cl);
        if (!child) { rc = ENOMEM; break; }
#ifdef ZZ_OS_WINDOWS
        snprintf(child, cl, "%s\\%s", dir, names[i]);
#else
        snprintf(child, cl, "%s/%s", dir, names[i]);
#endif
        if (*len == *cap) {
            size_t nc = (*cap == 0) ? 16 : *cap * 2;
            char **nb = (char **)realloc(*out, nc * sizeof(char *));
            if (!nb) { free(child); rc = ENOMEM; break; }
            *out = nb;
            *cap = nc;
        }
        (*out)[(*len)++] = child;
        // lstat (never stat): symlinked dirs are recorded but never
        // descended — matching the VM (`DirEntry::file_type` does not
        // traverse symlinks) and immune to symlink cycles.
#ifdef ZZ_OS_WINDOWS
        struct stat st;
        int is_dir = stat(child, &st) == 0
            && (st.st_mode & _S_IFMT) == _S_IFDIR
            && !(GetFileAttributesA(child) & FILE_ATTRIBUTE_REPARSE_POINT);
#else
        struct stat st;
        int is_dir = lstat(child, &st) == 0 && S_ISDIR(st.st_mode);
#endif
        if (is_dir) {
            rc = zz_fs_walk_into(child, out, len, cap);
        }
    }
    for (size_t i = 0; i < n; i++) free(names[i]);
    free(names);
    return rc;
}

// fs.walk_dir(path) → Result<[str]> (sorted full paths, recursive).
zz_value zz_fs_walk_dir(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_fs_top_up();
    struct stat st;
    if (stat(p, &st) != 0) return zz_fs_err1("walk_dir", p, errno);
#ifdef ZZ_OS_WINDOWS
    if ((st.st_mode & _S_IFMT) != _S_IFDIR) return zz_fs_err1("walk_dir", p, ENOTDIR);
#else
    if (!S_ISDIR(st.st_mode)) return zz_fs_err1("walk_dir", p, ENOTDIR);
#endif
    char **paths = NULL;
    size_t len = 0, cap = 0;
    int rc = zz_fs_walk_into(p, &paths, &len, &cap);
    if (rc != 0) {
        for (size_t i = 0; i < len; i++) free(paths[i]);
        free(paths);
        return zz_fs_err1("walk_dir", p, rc);
    }
    // Final global sort so VM and AOT agree byte-for-byte. qsort (O(n log n)
    // instead of insertion sort O(n²)); paths are unique so instability is fine.
    qsort(paths, len, sizeof(char *), zz_vfs_str_cmp);
    zz_value out = zz_array_new();
    for (size_t i = 0; i < len; i++) {
        zz_array_push(out.arr, zz_str_new(paths[i], strlen(paths[i])));
        free(paths[i]);
    }
    free(paths);
    return zz_variant_ok(out);
}

// fs.stat(path) → Result<dict<str,str>> with size, modified_ms,
// created_ms, is_file, is_dir, readonly (all strings — Dict<Str,Str>
// keeps the checker + codegen uniform across engines).
zz_value zz_fs_stat(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    struct stat st;
    if (stat(p, &st) != 0) return zz_fs_err1("stat", p, errno);
    char sizeb[32], modb[32], creb[32];
    snprintf(sizeb, sizeof sizeb, "%lld", (long long)st.st_size);
#if defined(ZZ_OS_MACOS)
    long long modms = (long long)st.st_mtimespec.tv_sec * 1000
        + st.st_mtimespec.tv_nsec / 1000000;
#ifdef st_birthtime
    long long crems = (long long)st.st_birthtimespec.tv_sec * 1000
        + st.st_birthtimespec.tv_nsec / 1000000;
#else
    long long crems = 0;
#endif
#elif defined(ZZ_OS_WINDOWS)
    long long modms = (long long)st.st_mtime * 1000;
    long long crems = (long long)st.st_ctime * 1000;
#else
    long long modms = (long long)st.st_mtim.tv_sec * 1000
        + st.st_mtim.tv_nsec / 1000000;
    long long crems = 0;
#endif
    snprintf(modb, sizeof modb, "%lld", modms);
    snprintf(creb, sizeof creb, "%lld", crems);
#ifdef ZZ_OS_WINDOWS
    int is_file = (st.st_mode & _S_IFMT) == _S_IFREG;
    int is_dir = (st.st_mode & _S_IFMT) == _S_IFDIR;
    int readonly = (st.st_mode & _S_IWRITE) == 0;
#else
    int is_file = S_ISREG(st.st_mode);
    int is_dir = S_ISDIR(st.st_mode);
    int readonly = (st.st_mode & 0222) == 0;
#endif
    zz_value d = zz_dict_new();
    zz_dict_set(d.dict, zz_str_static("size"), zz_str_new(sizeb, strlen(sizeb)));
    zz_dict_set(d.dict, zz_str_static("modified_ms"), zz_str_new(modb, strlen(modb)));
    zz_dict_set(d.dict, zz_str_static("created_ms"), zz_str_new(creb, strlen(creb)));
    zz_dict_set(d.dict, zz_str_static("is_file"),
                zz_str_new(is_file ? "true" : "false", is_file ? 4 : 5));
    zz_dict_set(d.dict, zz_str_static("is_dir"),
                zz_str_new(is_dir ? "true" : "false", is_dir ? 4 : 5));
    zz_dict_set(d.dict, zz_str_static("readonly"),
                zz_str_new(readonly ? "true" : "false", readonly ? 4 : 5));
    return zz_variant_ok(d);
}

// ---- streaming handles (ZZ_FILE) ----------------------------------------

struct zz_file {
    FILE *fp;
    char *path;   // owned copy for diagnostics
    int closed;
    int writable;
};

static struct zz_file *zz_file_alloc(FILE *fp, const char *path, int writable) {
    struct zz_file *f = (struct zz_file *)malloc(sizeof(struct zz_file));
    if (!f) return NULL;
    f->fp = fp;
    f->path = copy_cstr(path, strlen(path));
    f->closed = 0;
    f->writable = writable;
    return f;
}

// Release a `ZZ_FILE` handle: close the underlying FILE if still open, free
// the owned path copy and the handle struct itself, then null the slot.
// Idempotent: after a prior `zz_fs_close` the fields are already
// NULL/closed, so this only frees the struct. Called from `zz_release` and
// thus from cleanup attributes on every exit path.
void zz_release_file_handle(zz_value *v) {
    if (v->file) {
        if (!v->file->closed && v->file->fp) fclose(v->file->fp);
        free(v->file->path);
        free(v->file);
        v->file = NULL;
    }
}

static zz_value zz_file_closed_err(const char *op) {
    size_t n = strlen("fs:") + strlen(op) + strlen(":closed") + 1;
    char *msg = (char *)malloc(n);
    if (!msg) return zz_variant_err(zz_str_static("fs:closed"));
    snprintf(msg, n, "fs:%s:closed", op);
    return zz_variant_err(zz_str_owned(msg));
}

// fs.open(path, mode) → Result<file> where mode ∈ {r, w, a}.
zz_value zz_fs_open(zz_value path, zz_value mode, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    const char *m = zz_fs_cstr(mode);
    if (!p || !m) { *err = 1; return zz_unit(); }
    const char *fmode = NULL;
    if (strcmp(m, "r") == 0) fmode = "rb";
    else if (strcmp(m, "w") == 0) fmode = "wb";
    else if (strcmp(m, "a") == 0) fmode = "ab";
    if (!fmode) {
        size_t n = strlen("fs:open:invalid_input: ") + strlen(p)
            + strlen(" (mode must be one of r, w, a)") + 1;
        char *msg = (char *)malloc(n);
        if (!msg) return zz_variant_err(zz_str_static("fs:open:invalid_input"));
        snprintf(msg, n, "fs:open:invalid_input: %s (mode must be one of r, w, a)", p);
        return zz_variant_err(zz_str_owned(msg));
    }
    if (fmode[0] != 'r') zz_fs_cache_invalidate_value(path);
    zz_fs_top_up();
    FILE *fp = fopen(p, fmode);
    if (!fp) return zz_fs_err1("open", p, errno);
    struct zz_file *f = zz_file_alloc(fp, p, fmode[0] != 'r');
    if (!f) {
        fclose(fp);
        return zz_variant_err(zz_str_static("fs:open:io_error"));
    }
    return zz_variant_ok((zz_value){ZZ_FILE, {.file = f}});
}

// file.read_chunk(f, n) → Result<str> ("" at EOF).
zz_value zz_fs_read_chunk(zz_value f, zz_value n, int *err) {
    (void)err;
    if (f.tag != ZZ_FILE || !f.file || f.file->closed || !f.file->fp) {
        return zz_file_closed_err("read_chunk");
    }
    if (n.tag != ZZ_INT || n.i < 0) { *err = 1; return zz_unit(); }
    size_t want = (size_t)n.i;
    if (want > 8 * 1024 * 1024) want = 8 * 1024 * 1024;
    zz_fs_top_up();
    // Heap temp + copy (disk-bound anyway): keeps error paths leak-free
    // without reaching into the string allocator's ownership rules.
    char *tmp = (char *)malloc(want > 0 ? want : 1);
    if (!tmp) return zz_fs_err1("read_chunk", f.file->path ? f.file->path : "?", ENOMEM);
    size_t got = want > 0 ? fread(tmp, 1, want, f.file->fp) : 0;
    if (got == 0 && ferror(f.file->fp)) {
        free(tmp);
        return zz_fs_err1("read_chunk", f.file->path ? f.file->path : "?", EIO);
    }
    zz_value s = zz_str_new(tmp, got);
    free(tmp);
    return zz_variant_ok(s);
}

// file.write_chunk(f, data) → Result<int> (bytes written).
zz_value zz_fs_write_chunk(zz_value f, zz_value data, int *err) {
    (void)err;
    if (f.tag != ZZ_FILE || !f.file || f.file->closed || !f.file->fp) {
        return zz_file_closed_err("write_chunk");
    }
    if (data.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (f.file->path != NULL && f.file->writable) zz_fs_cache_invalidate(f.file->path);
    zz_fs_top_up();
    size_t w = fwrite(zz_str_cptr(data.s), 1, data.s->len, f.file->fp);
    if (w != data.s->len) {
        return zz_fs_err1("write_chunk", f.file->path ? f.file->path : "?", EIO);
    }
    return zz_variant_ok((zz_value){ZZ_INT, {.i = (int64_t)w}});
}

// file.seek(f, pos) → Result<int> (absolute from start).
zz_value zz_fs_seek(zz_value f, zz_value pos, int *err) {
    (void)err;
    if (f.tag != ZZ_FILE || !f.file || f.file->closed || !f.file->fp) {
        return zz_file_closed_err("seek");
    }
    if (pos.tag != ZZ_INT || pos.i < 0) { *err = 1; return zz_unit(); }
    zz_fs_top_up();
    if (fseek(f.file->fp, (long)pos.i, SEEK_SET) != 0) {
        return zz_fs_err1("seek", f.file->path ? f.file->path : "?", errno);
    }
    long at = ftell(f.file->fp);
    return zz_variant_ok((zz_value){ZZ_INT, {.i = (int64_t)(at < 0 ? 0 : at)}});
}

// file.flush(f) → Result<unit>
zz_value zz_fs_flush(zz_value f, int *err) {
    (void)err;
    if (f.tag != ZZ_FILE || !f.file || f.file->closed || !f.file->fp) {
        return zz_file_closed_err("flush");
    }
    if (f.file->path != NULL && f.file->writable) zz_fs_cache_invalidate(f.file->path);
    zz_fs_top_up();
    if (fflush(f.file->fp) != 0) {
        return zz_fs_err1("flush", f.file->path ? f.file->path : "?", errno);
    }
    return zz_variant_ok(zz_unit());
}

// file.close(f) → Result<unit> (idempotent).
zz_value zz_fs_close(zz_value f, int *err) {
    (void)err;
    if (f.tag != ZZ_FILE || !f.file) return zz_variant_ok(zz_unit());
    if (!f.file->closed && f.file->fp) {
        if (f.file->path != NULL && f.file->writable) zz_fs_cache_invalidate(f.file->path);
        fflush(f.file->fp);
        fclose(f.file->fp);
        f.file->fp = NULL;
    }
    f.file->closed = 1;
    // Do NOT free `f.file` or `f.file->path` here: `zz_release` owns freeing
    // the handle struct (see the ZZ_FILE case in core.h). Freeing here would
    // double-free when the handle value is later released (e.g. cleanup attr).
    return zz_variant_ok(zz_unit());
}

// file.read_chunk_bytes(f, n) → Result<bytes> (binary-safe; empty at EOF).
zz_value zz_fs_read_chunk_bytes(zz_value f, zz_value n, int *err) {
    (void)err;
    if (f.tag != ZZ_FILE || !f.file || f.file->closed || !f.file->fp) {
        return zz_file_closed_err("read_chunk_bytes");
    }
    if (n.tag != ZZ_INT || n.i < 0) { *err = 1; return zz_unit(); }
    size_t want = (size_t)n.i;
    if (want > 8 * 1024 * 1024) want = 8 * 1024 * 1024;
    zz_fs_top_up();
    unsigned char *tmp = (unsigned char *)malloc(want > 0 ? want : 1);
    if (!tmp) return zz_fs_err1("read_chunk_bytes", f.file->path ? f.file->path : "?", ENOMEM);
    size_t got = want > 0 ? fread(tmp, 1, want, f.file->fp) : 0;
    if (got == 0 && ferror(f.file->fp)) {
        free(tmp);
        return zz_fs_err1("read_chunk_bytes", f.file->path ? f.file->path : "?", EIO);
    }
    return zz_variant_ok(zz_bytes_take(tmp, got));
}

// ---- cross-platform path lexing (mirrors natives/fs/path.rs) ---------------
//
// Style follows the binary's target (`ZZ_OS_WINDOWS` → `\`, else `/`),
// matching the VM side, which resolves `sys.os()` at call time. Both
// engines accept both separators as input.
#ifdef ZZ_OS_WINDOWS
#define ZZ_PATH_SEP '\\'
#define ZZ_PATH_WIN 1
#else
#define ZZ_PATH_SEP '/'
#define ZZ_PATH_WIN 0
#endif

static int zz_path_is_sep(char c) { return c == '/' || c == '\\'; }

// Growable byte buffer owned by the caller (freed on every path).
struct zz_path_buf { char *p; size_t len; size_t cap; };
static void zz_path_push(struct zz_path_buf *b, const char *s, size_t n) {
    if (b->len + n + 1 > b->cap) {
        size_t cap = b->cap ? b->cap * 2 : 64;
        while (cap < b->len + n + 1) cap *= 2;
        char *np = (char *)realloc(b->p, cap);
        if (!np) return; // OOM: caller falls back to a static string
        b->p = np;
        b->cap = cap;
    }
    memcpy(b->p + b->len, s, n);
    b->len += n;
    b->p[b->len] = '\0';
}
static void zz_path_push1(struct zz_path_buf *b, char c) { zz_path_push(b, &c, 1); }

// Normalize `p` (NUL-terminated) into a fresh `zz_str`. Never fails from
// ZZ's perspective: OOM falls back to "." (total, like the VM's infallible
// string ops).
static zz_value zz_path_normalize_str(const char *p) {
    struct zz_path_buf out = {NULL, 0, 0};
    size_t n = strlen(p);
    if (n == 0) return zz_str_static(".");
    // Prefix end (exclusive) + whether `..` clamps (rooted, non-drive-relative).
    size_t pre_end = 0;
    int rooted = 0;
    if (ZZ_PATH_WIN) {
        if (n >= 2 && zz_path_is_sep(p[0]) && zz_path_is_sep(p[1])) {
            // UNC: `\\server\share`.
            size_t i = 2;
            for (int k = 0; k < 2; k++) {
                while (i < n && zz_path_is_sep(p[i])) i++;
                size_t s = i;
                while (i < n && !zz_path_is_sep(p[i])) i++;
                if (s == i) break;
                if (k == 1) pre_end = i;
            }
            if (pre_end == 0) pre_end = i;
            zz_path_push1(&out, ZZ_PATH_SEP);
            zz_path_push1(&out, ZZ_PATH_SEP);
            // Re-emit `server/share` canonically (skip separators).
            size_t j = 2;
            int first = 1;
            while (j < pre_end) {
                while (j < pre_end && zz_path_is_sep(p[j])) j++;
                size_t s = j;
                while (j < pre_end && !zz_path_is_sep(p[j])) j++;
                if (j > s) {
                    if (!first) zz_path_push1(&out, ZZ_PATH_SEP);
                    zz_path_push(&out, p + s, j - s);
                    first = 0;
                }
            }
            rooted = 1;
        } else if (n >= 2 && ((p[0] >= 'A' && p[0] <= 'Z') || (p[0] >= 'a' && p[0] <= 'z'))
                   && p[1] == ':') {
            zz_path_push(&out, p, 1);
            zz_path_push1(&out, ':');
            pre_end = 2;
            if (n > 2 && zz_path_is_sep(p[2])) {
                zz_path_push1(&out, ZZ_PATH_SEP);
                pre_end = 3;
                rooted = 1;
            }
        } else if (n >= 1 && zz_path_is_sep(p[0])) {
            // Rooted on the current drive (`\x`).
            zz_path_push1(&out, ZZ_PATH_SEP);
            pre_end = 1;
            rooted = 1;
        }
    } else {
        if (zz_path_is_sep(p[0])) {
            zz_path_push1(&out, '/');
            pre_end = 1;
            rooted = 1;
        }
    }
    // Segment stack: offsets into a kept-segment list (index/len pairs).
    size_t *idx = (size_t *)malloc(sizeof(size_t) * (n + 1));
    size_t *slen = (size_t *)malloc(sizeof(size_t) * (n + 1));
    size_t kept = 0;
    if (!idx || !slen) {
        free(idx);
        free(slen);
        free(out.p);
        return zz_str_static(".");
    }
    size_t i = pre_end;
    // Collapse separators right after a rooted prefix (`C://x` → `C:\x`).
    if (pre_end > 0) {
        while (i < n && zz_path_is_sep(p[i])) i++;
    }
    while (i < n) {
        while (i < n && zz_path_is_sep(p[i])) i++;
        if (i >= n) break;
        size_t s = i;
        while (i < n && !zz_path_is_sep(p[i])) i++;
        size_t e = i; // e > s: separators were skipped above
        if (e - s == 1 && p[s] == '.') continue;
        if (e - s == 2 && p[s] == '.' && p[s + 1] == '.') {
            // Pop a real segment only; `..` never cancels `..`.
            if (kept > 0) {
                size_t li = idx[kept - 1];
                size_t ll = slen[kept - 1];
                if (!(ll == 2 && p[li] == '.' && p[li + 1] == '.')) {
                    kept--;
                    continue;
                }
            }
            if (!rooted) {
                idx[kept] = s;
                slen[kept] = 2;
                kept++;
            }
            continue;
        }
        idx[kept] = s;
        slen[kept] = e - s;
        kept++;
    }
    for (size_t k = 0; k < kept; k++) {
        if (out.len > 0 && out.p[out.len - 1] != ZZ_PATH_SEP) zz_path_push1(&out, ZZ_PATH_SEP);
        zz_path_push(&out, p + idx[k], slen[k]);
    }
    free(idx);
    free(slen);
    if (out.len == 0) {
        free(out.p);
        return zz_str_static(".");
    }
    zz_value v = zz_str_new(out.p, out.len);
    free(out.p);
    return v;
}

// Last separator position in a NUL string, or -1.
static long zz_path_rsep(const char *p) {
    long at = -1;
    for (long i = 0; p[i]; i++) {
        if (zz_path_is_sep(p[i])) at = i;
    }
    return at;
}

zz_value zz_fs_normalize(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    return zz_path_normalize_str(p);
}

zz_value zz_fs_join(zz_value a, zz_value b, int *err) {
    (void)err;
    const char *pa = zz_fs_cstr(a);
    const char *pb = zz_fs_cstr(b);
    if (!pa || !pb) { *err = 1; return zz_unit(); }
    if (pb[0] == '\0') return zz_path_normalize_str(pa);
    // `b` absolute → wins (same rule as `fs.is_absolute` on raw input).
    int b_abs;
    if (ZZ_PATH_WIN) {
        b_abs = zz_path_is_sep(pb[0])  // UNC `\\s\..` or rooted `\x`
            || (pb[0] && pb[1] == ':' && ((pb[0] >= 'A' && pb[0] <= 'Z') || (pb[0] >= 'a' && pb[0] <= 'z'))
                && pb[2] && zz_path_is_sep(pb[2]));  // drive-absolute `C:\`
    } else {
        b_abs = zz_path_is_sep(pb[0]);
    }
    if (b_abs) return zz_path_normalize_str(pb);
    if (pa[0] == '\0') return zz_path_normalize_str(pb);
    size_t na = strlen(pa), nbb = strlen(pb);
    char *cat = (char *)malloc(na + nbb + 2);
    if (!cat) return zz_str_static(".");
    memcpy(cat, pa, na);
    cat[na] = '/';
    memcpy(cat + na + 1, pb, nbb + 1);
    zz_value v = zz_path_normalize_str(cat);
    free(cat);
    return v;
}

zz_value zz_fs_basename(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_value n = zz_path_normalize_str(p);
    const char *q = zz_str_cptr(n.s);
    size_t len = n.s->len;
    if (len == 1 && q[0] == ZZ_PATH_SEP) return n; // root
    if (ZZ_PATH_WIN && len == 3 && q[1] == ':' && q[2] == ZZ_PATH_SEP) return n; // drive root
    if (len == 1 && q[0] == '.') return n;
    long at = zz_path_rsep(q);
    if (at < 0) return n;
    zz_value v = zz_str_new(q + at + 1, len - (size_t)at - 1);
    zz_release(&n);
    return v;
}

zz_value zz_fs_dirname(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_value n = zz_path_normalize_str(p);
    const char *q = zz_str_cptr(n.s);
    size_t len = n.s->len;
    long at = zz_path_rsep(q);
    if (at < 0) {
        zz_release(&n);
        return zz_str_static(".");
    }
    if (at == 0) {
        zz_release(&n);
        return zz_str_new(&((char){ZZ_PATH_SEP}), 1);
    }
    if (ZZ_PATH_WIN && at == 2 && q[1] == ':') { // `C:\x` → `C:\`
        zz_value v = zz_str_new(q, 3);
        zz_release(&n);
        return v;
    }
    zz_value v = zz_str_new(q, (size_t)at);
    zz_release(&n);
    (void)len;
    return v;
}

zz_value zz_fs_is_absolute(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    int abs = 0;
    if (ZZ_PATH_WIN) {
        if (p[0] && zz_path_is_sep(p[0]) && p[1] && zz_path_is_sep(p[1])) {
            abs = 1; // UNC
        } else if (p[0] && p[1] == ':' && ((p[0] >= 'A' && p[0] <= 'Z')
                                           || (p[0] >= 'a' && p[0] <= 'z'))) {
            abs = (p[2] != '\0' && zz_path_is_sep(p[2]));
        }
    } else {
        abs = zz_path_is_sep(p[0]);
    }
    return (zz_value){ZZ_BOOL, {.b = abs}};
}

zz_value zz_fs_extension(zz_value path, int *err) {
    int e = 0;
    zz_value b = zz_fs_basename(path, &e);
    if (e) { *err = e; return zz_unit(); }
    const char *q = zz_str_cptr(b.s);
    size_t len = b.s->len;
    if (len == 0 || (len == 1 && q[0] == '.') || (len == 2 && q[0] == '.' && q[1] == '.')) {
        return b;
    }
    long dot = -1;
    for (long k = 0; q[k]; k++) {
        if (q[k] == '.') dot = k;
    }
    if (dot <= 0) {
        zz_release(&b);
        return zz_str_static("");
    }
    zz_value v = zz_str_new(q + dot + 1, len - (size_t)dot - 1);
    zz_release(&b);
    return v;
}

// ---- virtual filesystem providers (mirrors `natives/fs/vfs.rs`) ------------
//
// Handle = process-lifetime `zz_vfs` (never freed — same discipline as
// `zz_file`). Tree providers keep an O(n) entry list; right for test,
// cache, and asset scale (not a database).

struct zz_vfs_entry {
    char *path;              // canonical `/`-rooted key (owned)
    unsigned char *data;     // file bytes (NULL for dirs)
    size_t len;
    int is_dir;
    struct zz_vfs_entry *next;
};

struct zz_vfs {
    int kind;                // 0 = os, 1 = mem, 2 = tar, 3 = embed
    struct zz_vfs_entry *entries;
};

static struct zz_vfs_entry *zz_vfs_find(struct zz_vfs *v, const char *key) {
    for (struct zz_vfs_entry *e = v->entries; e; e = e->next) {
        if (strcmp(e->path, key) == 0) return e;
    }
    return NULL;
}

// Canonical virtual key: normalize, root at `/`, force `/` separators.
static char *zz_vfs_key(const char *raw) {
    zz_value n = zz_path_normalize_str(raw);
    const char *q = zz_str_cptr(n.s);
    size_t len = n.s->len;
    char *key;
    if ((len == 1 && q[0] == '.') || len == 0) {
        key = copy_cstr("/", 1);
    } else if (q[0] == '/' || q[0] == '\\') {
        key = (char *)malloc(len + 1);
        if (key) {
            for (size_t i = 0; i <= len; i++) key[i] = q[i] == '\\' ? '/' : q[i];
        }
    } else if ((len == 2 && q[0] == '.' && q[1] == '.')
               || (len > 3 && q[0] == '.' && q[1] == '.' && (q[2] == '/' || q[2] == '\\'))) {
        key = copy_cstr("/", 1); // `..` above the virtual root clamps
    } else {
        key = (char *)malloc(len + 2);
        if (key) {
            key[0] = '/';
            for (size_t i = 0; i <= len; i++) key[i + 1] = q[i] == '\\' ? '/' : q[i];
        }
    }
    zz_release(&n);
    return key;
}

static int zz_vfs_is_dir_key(struct zz_vfs *v, const char *key) {
    if (strcmp(key, "/") == 0) return 1;
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    return e && e->is_dir;
}

// Create implied parents of `key` (all but the last segment).
static int zz_vfs_mkdir_parents(struct zz_vfs *v, const char *key) {
    // Collect segment boundaries first so insertion can't disturb parsing.
    const char *seps[256];
    size_t nsep = 0;
    for (const char *p = key; *p && nsep < 256; p++) {
        if (*p == '/') seps[nsep++] = p;
    }
    // Parents = prefixes ending before each `/` after the first, excluding
    // the full key itself (last segment is the file/dir being created).
    for (size_t k = 1; k < nsep; k++) {
        size_t plen = (size_t)(seps[k] - key);
        if (plen == 0) continue;
        char *parent = (char *)malloc(plen + 1);
        if (!parent) return -1;
        memcpy(parent, key, plen);
        parent[plen] = '\0';
        struct zz_vfs_entry *e = zz_vfs_find(v, parent);
        if (!e) {
            e = (struct zz_vfs_entry *)malloc(sizeof(struct zz_vfs_entry));
            if (!e) {
                free(parent);
                return -1;
            }
            e->path = parent;
            e->data = NULL;
            e->len = 0;
            e->is_dir = 1;
            e->next = v->entries;
            v->entries = e;
        } else {
            free(parent);
            if (!e->is_dir) return -1; // file blocks the path
        }
    }
    return 0;
}

static zz_value zz_vfs_at_closed(const char *op) {
    size_t n = strlen("fs:") + strlen(op) + strlen(":closed") + 1;
    char *msg = (char *)malloc(n);
    if (!msg) return zz_variant_err(zz_str_static("fs:closed"));
    snprintf(msg, n, "fs:%s:closed", op);
    return zz_variant_err(zz_str_owned(msg));
}

static zz_value zz_vfs_code_err(const char *op, const char *path, const char *code) {
    size_t n = strlen("fs:") + strlen(op) + 1 + strlen(code) + 2 + strlen(path) + 1;
    char *msg = (char *)malloc(n);
    if (!msg) return zz_variant_err(zz_str_static("fs:io_error"));
    snprintf(msg, n, "fs:%s:%s: %s", op, code, path);
    return zz_variant_err(zz_str_owned(msg));
}

static zz_value zz_vfs_readonly_err(const char *op, const char *path) {
    size_t n = strlen("fs:") + strlen(op)
        + strlen(":invalid_input: ") + strlen(path) + strlen(" (read-only filesystem)") + 1;
    char *msg = (char *)malloc(n);
    if (!msg) return zz_variant_err(zz_str_static("fs:invalid_input"));
    snprintf(msg, n, "fs:%s:invalid_input: %s (read-only filesystem)", op, path);
    return zz_variant_err(zz_str_owned(msg));
}

static int zz_vfs_check(zz_value fsys, struct zz_vfs **out) {
    if (fsys.tag != ZZ_VFS || !fsys.vfs) return 0;
    *out = fsys.vfs;
    return 1;
}

// Parse a plain (uncompressed) tar image into `v`. Regular files and
// dirs only; GNU long names (`L`) apply to the next entry. Returns NULL
// on success or a malloc'd reason string.
static char *zz_vfs_parse_tar(struct zz_vfs *v, const unsigned char *bytes, size_t total) {
    size_t i = 0;
    char *longname = NULL;
    while (i + 512 <= total) {
        const unsigned char *hdr = bytes + i;
        int allzero = 1;
        for (size_t k = 0; k < 512; k++) {
            if (hdr[k]) {
                allzero = 0;
                break;
            }
        }
        if (allzero) break;
        char name[512];
        size_t nlen = 0;
        while (nlen < 100 && hdr[nlen]) nlen++;
        size_t plen = 0;
        while (plen < 155 && hdr[345 + plen]) plen++;
        if (plen > 0) {
            size_t cp = plen < 200 ? plen : 200;
            memcpy(name, hdr + 345, cp);
            name[cp] = '/';
            size_t cn = nlen < 300 ? nlen : 300;
            if (cp + 1 + cn > sizeof(name) - 1) cn = sizeof(name) - 1 - cp - 1;
            memcpy(name + cp + 1, hdr, cn);
            nlen = cp + 1 + cn;
        } else {
            size_t cn = nlen < sizeof(name) - 1 ? nlen : sizeof(name) - 1;
            memcpy(name, hdr, cn);
            nlen = cn;
        }
        name[nlen] = '\0';
        char sizef[13];
        memcpy(sizef, hdr + 124, 12);
        sizef[12] = '\0';
        char *end = NULL;
        unsigned long size = strtoul(sizef, &end, 8);
        if (end == sizef) {
            free(longname);
            char *m = (char *)malloc(128);
            if (m) snprintf(m, 128, "malformed size field for entry `%.64s`", name);
            return m;
        }
        unsigned char typeflag = hdr[156];
        i += 512;
        if (size > total || i > total - size) {
            free(longname);
            char *m = (char *)malloc(128);
            if (m) snprintf(m, 128, "truncated data for entry `%.64s`", name);
            return m;
        }
        const unsigned char *data = bytes + i;
        i += (size + 511) / 512 * 512;
        if (typeflag == 'L') {
            free(longname);
            longname = (char *)malloc(size + 1);
            if (!longname) return copy_cstr("out of memory", 13);
            memcpy(longname, data, size);
            longname[size] = '\0';
            // Strip trailing NULs.
            size_t ll = size;
            while (ll > 0 && longname[ll - 1] == '\0') ll--;
            longname[ll] = '\0';
        } else if (typeflag == '0' || typeflag == '\0' || typeflag == '5') {
            const char *entry_name = longname ? longname : name;
            char *key = zz_vfs_key(entry_name);
            free(longname);
            longname = NULL;
            if (!key) return copy_cstr("out of memory", 13);
            if (typeflag == '5') {
                if (zz_vfs_mkdir_parents(v, key) != 0) {
                    free(key);
                    return copy_cstr("conflicting entry", 18);
                }
                if (!zz_vfs_find(v, key)) {
                    struct zz_vfs_entry *e = (struct zz_vfs_entry *)malloc(sizeof(*e));
                    if (!e) {
                        free(key);
                        return copy_cstr("out of memory", 13);
                    }
                    e->path = key;
                    e->data = NULL;
                    e->len = 0;
                    e->is_dir = 1;
                    e->next = v->entries;
                    v->entries = e;
                } else {
                    free(key);
                }
            } else {
                struct zz_vfs_entry *e = zz_vfs_find(v, key);
                if (e && e->is_dir) {
                    free(key);
                    return copy_cstr("conflicting entry", 18);
                }
                if (zz_vfs_mkdir_parents(v, key) != 0) {
                    free(key);
                    return copy_cstr("conflicting entry", 18);
                }
                if (!e) {
                    e = (struct zz_vfs_entry *)malloc(sizeof(*e));
                    if (!e) {
                        free(key);
                        return copy_cstr("out of memory", 13);
                    }
                    e->path = key;
                    e->data = NULL;
                    e->next = v->entries;
                    v->entries = e;
                } else {
                    free(key);
                }
                free(e->data);
                e->data = size ? (unsigned char *)malloc(size ? size : 1) : NULL;
                if (size && !e->data) return copy_cstr("out of memory", 13);
                if (size) memcpy(e->data, data, size);
                e->len = size;
                e->is_dir = 0;
            }
        } else {
            free(longname);
            longname = NULL;
        }
    }
    return NULL;
}

static struct zz_vfs *zz_vfs_alloc(int kind) {
    struct zz_vfs *v = (struct zz_vfs *)malloc(sizeof(struct zz_vfs));
    if (!v) return NULL;
    v->kind = kind;
    v->entries = NULL;
    return v;
}

zz_value zz_fs_osfs(zz_value unused, int *err) {
    (void)err;
    (void)unused;
    struct zz_vfs *v = zz_vfs_alloc(0);
    if (!v) return zz_variant_err(zz_str_static("fs:osfs:io_error"));
    return zz_variant_ok((zz_value){ZZ_VFS, {.vfs = v}});
}

zz_value zz_fs_memfs(zz_value unused, int *err) {
    (void)err;
    (void)unused;
    struct zz_vfs *v = zz_vfs_alloc(1);
    if (!v) return zz_variant_err(zz_str_static("fs:memfs:io_error"));
    return zz_variant_ok((zz_value){ZZ_VFS, {.vfs = v}});
}

zz_value zz_fs_tarfs(zz_value path, int *err) {
    (void)err;
    const char *p = zz_fs_cstr(path);
    if (!p) { *err = 1; return zz_unit(); }
    zz_fs_top_up();
    FILE *f = fopen(p, "rb");
    if (!f) return zz_fs_err1("tarfs", p, errno);
    fseek(f, 0, SEEK_END);
    long sz = ftell(f);
    fseek(f, 0, SEEK_SET);
    if (sz < 0) sz = 0;
    unsigned char *buf = (unsigned char *)malloc((size_t)sz > 0 ? (size_t)sz : 1);
    if (!buf) {
        fclose(f);
        return zz_fs_err1("tarfs", p, ENOMEM);
    }
    size_t n = fread(buf, 1, (size_t)sz, f);
    int ferr = ferror(f);
    fclose(f);
    if (ferr) {
        free(buf);
        return zz_fs_err1("tarfs", p, EIO);
    }
    struct zz_vfs *v = zz_vfs_alloc(2);
    if (!v) {
        free(buf);
        return zz_fs_err1("tarfs", p, ENOMEM);
    }
    char *reason = zz_vfs_parse_tar(v, buf, n);
    free(buf);
    if (reason) {
        // Free any entries parsed before the failure.
        struct zz_vfs_entry *e = v->entries;
        while (e) {
            struct zz_vfs_entry *nx = e->next;
            free(e->path);
            free(e->data);
            free(e);
            e = nx;
        }
        free(v);
        size_t mlen = strlen("fs:tarfs:invalid_input: ") + strlen(p) + 3 + strlen(reason) + 1;
        char *msg = (char *)malloc(mlen);
        if (!msg) {
            free(reason);
            return zz_variant_err(zz_str_static("fs:tarfs:invalid_input"));
        }
        snprintf(msg, mlen, "fs:tarfs:invalid_input: %s (%s)", p, reason);
        free(reason);
        return zz_variant_err(zz_str_owned(msg));
    }
    return zz_variant_ok((zz_value){ZZ_VFS, {.vfs = v}});
}

// Process-wide embed table (populated by `zz_embed_register`).
static struct zz_vfs_entry *zz_embed_entries = NULL;

void zz_embed_register(const char *name, const unsigned char *data, size_t len) {
    char *key = zz_vfs_key(name);
    if (!key) return;
    for (struct zz_vfs_entry *e = zz_embed_entries; e; e = e->next) {
        if (strcmp(e->path, key) == 0) {
            free(key);
            return; // first registration wins
        }
    }
    struct zz_vfs_entry *e = (struct zz_vfs_entry *)malloc(sizeof(*e));
    if (!e) {
        free(key);
        return;
    }
    e->path = key;
    e->len = len;
    e->is_dir = 0;
    e->data = len ? (unsigned char *)malloc(len) : NULL;
    if (len && !e->data) {
        free(key);
        free(e);
        return;
    }
    if (len) memcpy(e->data, data, len);
    e->next = zz_embed_entries;
    zz_embed_entries = e;
    // Implied parent dirs are resolved at lookup time (prefix scan), so no
    // separate dir entries are needed.
}

zz_value zz_fs_embedfs(zz_value unused, int *err) {
    (void)err;
    (void)unused;
    struct zz_vfs *v = zz_vfs_alloc(3);
    if (!v) return zz_variant_err(zz_str_static("fs:embedfs:io_error"));
    // Snapshot shares entry pointers (embed data is process-lifetime).
    for (struct zz_vfs_entry *e = zz_embed_entries; e; e = e->next) {
        struct zz_vfs_entry *c = (struct zz_vfs_entry *)malloc(sizeof(*c));
        if (!c) break;
        c->path = copy_cstr(e->path, strlen(e->path));
        if (!c->path) {
            free(c);
            break;
        }
        c->data = e->data;
        c->len = e->len;
        c->is_dir = 0;
        c->next = v->entries;
        v->entries = c;
    }
    return zz_variant_ok((zz_value){ZZ_VFS, {.vfs = v}});
}

// Lookup shared by tree providers (mem/tar/embed). Embed dirs resolve by
// prefix scan since only file entries are registered.
static struct zz_vfs_entry *zz_vfs_tree_find(struct zz_vfs *v, const char *key) {
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    if (e || v->kind != 3 || strcmp(key, "/") == 0) return e;
    // Embed dir? Any entry under `key/`.
    size_t klen = strlen(key);
    for (struct zz_vfs_entry *c = v->entries; c; c = c->next) {
        if (strncmp(c->path, key, klen) == 0 && c->path[klen] == '/') return c;
    }
    return NULL;
}

static int zz_vfs_tree_is_dir(struct zz_vfs *v, const char *key) {
    if (strcmp(key, "/") == 0) return 1;
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    if (e) return e->is_dir;
    if (v->kind != 3) return 0;
    size_t klen = strlen(key);
    for (struct zz_vfs_entry *c = v->entries; c; c = c->next) {
        if (strncmp(c->path, key, klen) == 0 && c->path[klen] == '/') return 1;
    }
    return 0;
}

static int zz_vfs_str_is_utf8(const unsigned char *d, size_t n) {
    size_t i = 0;
    while (i < n) {
        unsigned char c = d[i];
        size_t need;
        if (c < 0x80) need = 1;
        else if ((c & 0xE0) == 0xC0) need = 2;
        else if ((c & 0xF0) == 0xE0) need = 3;
        else if ((c & 0xF8) == 0xF0) need = 4;
        else return 0;
        if (i + need > n) return 0;
        for (size_t k = 1; k < need; k++) {
            if ((d[i + k] & 0xC0) != 0x80) return 0;
        }
        i += need;
    }
    return 1;
}

zz_value zz_fs_read_to_string_at(zz_value fsys, zz_value path, int *err) {
    (void)err;
    struct zz_vfs *v;
    if (!zz_vfs_check(fsys, &v)) return zz_vfs_at_closed("read_to_string_at");
    const char *p = zz_fs_cstr(path);
    if (!p || path.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (v->kind == 0) return zz_fs_read(path, err);
    char *key = zz_vfs_key(p);
    if (!key) return zz_vfs_code_err("read", p, "io_error");
    // Exact match only: a child entry must never stand in for its dir.
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    zz_value r;
    if (!e) {
        r = zz_vfs_code_err("read", p, zz_vfs_tree_is_dir(v, key) ? "io_error" : "not_found");
    } else if (e->is_dir) {
        r = zz_vfs_code_err("read", p, "io_error");
    } else if (!zz_vfs_str_is_utf8(e->data ? e->data : (unsigned char *)"", e->len)) {
        r = zz_vfs_code_err("read", p, "invalid_input");
    } else {
        r = zz_variant_ok(zz_str_new(e->data ? (char *)e->data : "", e->len));
    }
    free(key);
    return r;
}

zz_value zz_fs_read_bytes_at(zz_value fsys, zz_value path, int *err) {
    (void)err;
    struct zz_vfs *v;
    if (!zz_vfs_check(fsys, &v)) return zz_vfs_at_closed("read_bytes_at");
    const char *p = zz_fs_cstr(path);
    if (!p || path.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (v->kind == 0) return zz_fs_read_bytes(path, err);
    char *key = zz_vfs_key(p);
    if (!key) return zz_vfs_code_err("read_bytes", p, "io_error");
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    zz_value r;
    if (!e) {
        r = zz_vfs_code_err("read_bytes", p, zz_vfs_tree_is_dir(v, key) ? "io_error" : "not_found");
    } else if (e->is_dir) {
        r = zz_vfs_code_err("read_bytes", p, "io_error");
    } else {
        r = zz_variant_ok(zz_bytes_new(e->data, e->len));
    }
    free(key);
    return r;
}

zz_value zz_fs_write_at(zz_value fsys, zz_value path, zz_value data, int *err) {
    (void)err;
    struct zz_vfs *v;
    if (!zz_vfs_check(fsys, &v)) return zz_vfs_at_closed("write_at");
    const char *p = zz_fs_cstr(path);
    if (!p || path.tag != ZZ_STR || data.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (v->kind == 0) return zz_fs_write(path, data, err);
    if (v->kind != 1) return zz_vfs_readonly_err("write", p);
    const char *d = zz_str_cptr(data.s);
    size_t dlen = data.s->len;
    char *key = zz_vfs_key(p);
    if (!key) return zz_vfs_code_err("write", p, "io_error");
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    zz_value r;
    if (e && e->is_dir) {
        r = zz_vfs_code_err("write", p, "io_error");
    } else if (zz_vfs_mkdir_parents(v, key) != 0) {
        r = zz_vfs_code_err("write", p, "io_error");
    } else {
        if (!e) {
            e = (struct zz_vfs_entry *)malloc(sizeof(*e));
            if (!e) {
                free(key);
                return zz_vfs_code_err("write", p, "io_error");
            }
            e->path = key;
            key = NULL;
            e->data = NULL;
            e->next = v->entries;
            v->entries = e;
        }
        free(e->data);
        e->data = dlen ? (unsigned char *)malloc(dlen) : NULL;
        if (dlen && !e->data) {
            r = zz_vfs_code_err("write", p, "io_error");
        } else {
            if (dlen) memcpy(e->data, d, dlen);
            e->len = dlen;
            e->is_dir = 0;
            r = zz_variant_ok(zz_unit());
        }
    }
    free(key);
    return r;
}

zz_value zz_fs_append_at(zz_value fsys, zz_value path, zz_value data, int *err) {
    (void)err;
    struct zz_vfs *v;
    if (!zz_vfs_check(fsys, &v)) return zz_vfs_at_closed("append_at");
    const char *p = zz_fs_cstr(path);
    if (!p || path.tag != ZZ_STR || data.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (v->kind == 0) return zz_fs_append(path, data, err);
    if (v->kind != 1) return zz_vfs_readonly_err("append", p);
    const char *d = zz_str_cptr(data.s);
    size_t dlen = data.s->len;
    char *key = zz_vfs_key(p);
    if (!key) return zz_vfs_code_err("append", p, "io_error");
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    zz_value r;
    if (e && e->is_dir) {
        r = zz_vfs_code_err("append", p, "io_error");
    } else if (zz_vfs_mkdir_parents(v, key) != 0) {
        r = zz_vfs_code_err("append", p, "io_error");
    } else {
        if (!e) {
            e = (struct zz_vfs_entry *)malloc(sizeof(*e));
            if (!e) {
                free(key);
                return zz_vfs_code_err("append", p, "io_error");
            }
            e->path = key;
            key = NULL;
            e->data = NULL;
            e->len = 0;
            e->is_dir = 0;
            e->next = v->entries;
            v->entries = e;
        }
        unsigned char *nd = (unsigned char *)malloc(e->len + dlen + 1);
        if (!nd && e->len + dlen > 0) {
            r = zz_vfs_code_err("append", p, "io_error");
        } else {
            if (e->len) memcpy(nd, e->data, e->len);
            if (dlen) memcpy(nd + e->len, d, dlen);
            free(e->data);
            e->data = nd;
            e->len += dlen;
            r = zz_variant_ok(zz_unit());
        }
    }
    free(key);
    return r;
}

static zz_value zz_vfs_pred_at(zz_value fsys, zz_value path, int *err, const char *op, int want) {
    // want: 0 = exists, 1 = is_file, 2 = is_dir.
    (void)err;
    struct zz_vfs *v;
    if (!zz_vfs_check(fsys, &v)) {
        // Predicates never fail the program (mirror `exists` totality).
        return (zz_value){ZZ_BOOL, {.b = false}};
    }
    const char *p = zz_fs_cstr(path);
    if (!p || path.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (v->kind == 0) {
        if (want == 0) return zz_fs_exists(path, err);
        if (want == 1) return zz_fs_is_file(path, err);
        return zz_fs_is_dir(path, err);
    }
    char *key = zz_vfs_key(p);
    if (!key) return (zz_value){ZZ_BOOL, {.b = false}};
    // Exact match only: a child entry must never stand in for its dir
    // (embed registers files alone; dirs resolve by prefix scan).
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    int isdir = e ? e->is_dir : zz_vfs_tree_is_dir(v, key);
    free(key);
    (void)op;
    if (want == 0) return (zz_value){ZZ_BOOL, {.b = e != NULL || isdir}};
    if (want == 1) return (zz_value){ZZ_BOOL, {.b = e != NULL && !e->is_dir}};
    return (zz_value){ZZ_BOOL, {.b = isdir}};
}

zz_value zz_fs_exists_at(zz_value fsys, zz_value path, int *err) {
    return zz_vfs_pred_at(fsys, path, err, "exists_at", 0);
}

zz_value zz_fs_is_file_at(zz_value fsys, zz_value path, int *err) {
    return zz_vfs_pred_at(fsys, path, err, "is_file_at", 1);
}

zz_value zz_fs_is_dir_at(zz_value fsys, zz_value path, int *err) {
    return zz_vfs_pred_at(fsys, path, err, "is_dir_at", 2);
}

static int zz_vfs_str_cmp(const void *a, const void *b) {
    return strcmp(*(char *const *)a, *(char *const *)b);
}

zz_value zz_fs_read_dir_at(zz_value fsys, zz_value path, int *err) {
    (void)err;
    struct zz_vfs *v;
    if (!zz_vfs_check(fsys, &v)) return zz_vfs_at_closed("read_dir_at");
    const char *p = zz_fs_cstr(path);
    if (!p || path.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (v->kind == 0) return zz_fs_read_dir(path, err);
    char *key = zz_vfs_key(p);
    if (!key) return zz_vfs_code_err("read_dir", p, "io_error");
    // Exact match only (see read_to_string_at): dir-ness of implied
    // (embed) dirs resolves by prefix scan below.
    struct zz_vfs_entry *self = zz_vfs_find(v, key);
    int isdir = self ? self->is_dir : zz_vfs_tree_is_dir(v, key);
    if ((self && !self->is_dir) || (!self && !isdir)) {
        zz_value r = zz_vfs_code_err("read_dir", p,
                                     self ? "io_error" : "not_found");
        free(key);
        return r;
    }
    // Collect immediate children (dedup by linear scan — dir scale).
    char **names = NULL;
    size_t nnames = 0, cap = 0;
    size_t klen = strlen(key);
    for (struct zz_vfs_entry *e = v->entries; e; e = e->next) {
        const char *rel;
        if (strcmp(key, "/") == 0) {
            if (e->path[0] != '/' || e->path[1] == '\0') continue;
            rel = e->path + 1;
        } else {
            if (strncmp(e->path, key, klen) != 0 || e->path[klen] != '/') continue;
            rel = e->path + klen + 1;
        }
        if (*rel == '\0' || strchr(rel, '/')) continue;
        int dup = 0;
        for (size_t k = 0; k < nnames; k++) {
            if (strcmp(names[k], rel) == 0) {
                dup = 1;
                break;
            }
        }
        if (dup) continue;
        if (nnames == cap) {
            size_t ncap = cap ? cap * 2 : 16;
            char **nn = (char **)realloc(names, ncap * sizeof(char *));
            if (!nn) break;
            names = nn;
            cap = ncap;
        }
        names[nnames++] = e->path + (rel - e->path);
    }
    qsort(names, nnames, sizeof(char *), zz_vfs_str_cmp);
    zz_value out = zz_array_new();
    for (size_t k = 0; k < nnames; k++) {
        zz_array_push(out.arr, zz_str_new(names[k], strlen(names[k])));
    }
    free(names);
    free(key);
    return zz_variant_ok(out);
}

zz_value zz_fs_mkdir_all_at(zz_value fsys, zz_value path, int *err) {
    (void)err;
    struct zz_vfs *v;
    if (!zz_vfs_check(fsys, &v)) return zz_vfs_at_closed("mkdir_all_at");
    const char *p = zz_fs_cstr(path);
    if (!p || path.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (v->kind == 0) return zz_fs_mkdir_all(path, err);
    if (v->kind != 1) return zz_vfs_readonly_err("mkdir_all", p);
    char *key = zz_vfs_key(p);
    if (!key) return zz_vfs_code_err("mkdir_all", p, "io_error");
    struct zz_vfs_entry *e = zz_vfs_find(v, key);
    zz_value r;
    if (e && !e->is_dir) {
        r = zz_vfs_code_err("mkdir_all", p, "already_exists");
    } else if (zz_vfs_mkdir_parents(v, key) != 0) {
        r = zz_vfs_code_err("mkdir_all", p, "io_error");
    } else if (!e && strcmp(key, "/") != 0) {
        e = (struct zz_vfs_entry *)malloc(sizeof(*e));
        if (!e) {
            r = zz_vfs_code_err("mkdir_all", p, "io_error");
        } else {
            e->path = key;
            key = NULL;
            e->data = NULL;
            e->len = 0;
            e->is_dir = 1;
            e->next = v->entries;
            v->entries = e;
            r = zz_variant_ok(zz_unit());
        }
    } else {
        r = zz_variant_ok(zz_unit());
    }
    free(key);
    return r;
}

zz_value zz_fs_remove_file_at(zz_value fsys, zz_value path, int *err) {
    (void)err;
    struct zz_vfs *v;
    if (!zz_vfs_check(fsys, &v)) return zz_vfs_at_closed("remove_file_at");
    const char *p = zz_fs_cstr(path);
    if (!p || path.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    if (v->kind == 0) return zz_fs_remove(path, err);
    if (v->kind != 1) return zz_vfs_readonly_err("remove_file", p);
    char *key = zz_vfs_key(p);
    if (!key) return zz_vfs_code_err("remove_file", p, "io_error");
    struct zz_vfs_entry **link = &v->entries;
    zz_value r = zz_vfs_code_err("remove_file", p, "not_found");
    while (*link) {
        struct zz_vfs_entry *e = *link;
        if (strcmp(e->path, key) == 0) {
            if (e->is_dir) {
                r = zz_vfs_code_err("remove_file", p, "io_error");
                break;
            }
            *link = e->next;
            free(e->path);
            free(e->data);
            free(e);
            r = zz_variant_ok(zz_unit());
            break;
        }
        link = &e->next;
    }
    free(key);
    return r;
}

// encoding.url_encode(s)
zz_value zz_encoding_url_encode(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) return s;
    static const char hex[] = "0123456789ABCDEF";
    const char *src = zz_str_cptr(s.s);
    size_t len = s.s->len;
    // Worst case: every byte becomes %XX.
    zz_str *out = str_alloc(len * 3);
    size_t pos = 0;
    for (size_t i = 0; i < len; i++) {
        unsigned char c = (unsigned char)src[i];
        if ((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '-' || c == '_' || c == '.' || c == '~') {
            zz_str_ptr(out)[pos++] = c;
        } else {
            zz_str_ptr(out)[pos++] = '%';
            zz_str_ptr(out)[pos++] = hex[c >> 4];
            zz_str_ptr(out)[pos++] = hex[c & 0x0f];
        }
    }
    zz_str_ptr(out)[pos] = '\0';
    out->len = pos;
    return (zz_value){ZZ_STR, {.s = out}};
}

// encoding.url_decode(s) → Result<str>. Lookup table instead of strtol per
// %XX pair: ~5x faster.
zz_value zz_encoding_url_decode(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR)
        return zz_variant_err(zz_str_static("URL decode error: expected string"));
    static const signed char hex_val[256] = {
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        0,  1,  2,  3,  4,  5,  6,  7,  8,  9,  -1, -1, -1, -1, -1, -1,
        -1, 10, 11, 12, 13, 14, 15, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, 10, 11, 12, 13, 14, 15, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
    };
    if (s.tag != ZZ_STR)
        return zz_variant_err(zz_str_static("URL decode error: expected string"));
    const char *src = zz_str_cptr(s.s);
    size_t len = s.s->len;
    zz_str *out = str_alloc(len);
    size_t pos = 0;
    for (size_t i = 0; i < len; i++) {
        if (src[i] == '%' && i + 2 < len) {
            signed char hi = hex_val[(unsigned char)src[i + 1]];
            signed char lo = hex_val[(unsigned char)src[i + 2]];
            if (hi < 0 || lo < 0) {
                // Lenient like the VM's urlencoding: an invalid %XX is emitted
                // as a literal `%` rather than failing (e.g. url_decode("%zz")
                // must succeed, matching the VM).
                zz_str_ptr(out)[pos++] = '%';
                continue;
            }
            zz_str_ptr(out)[pos++] = (char)((hi << 4) | lo);
            i += 2;
        } else if (src[i] == '+') {
            zz_str_ptr(out)[pos++] = ' ';
        } else {
            zz_str_ptr(out)[pos++] = src[i];
        }
    }
    zz_str_ptr(out)[pos] = '\0';
    out->len = pos;
    return zz_variant_ok((zz_value){ZZ_STR, {.s = out}});
}

// encoding.base64_encode(s)
zz_value zz_encoding_base64_encode(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) return s;
    static const char tbl[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const unsigned char *src = (const unsigned char *)zz_str_cptr(s.s);
    size_t len = s.s->len;
    size_t out_len = 4 * ((len + 2) / 3);
    zz_str *out = str_alloc(out_len);
    size_t j = 0;
    for (size_t i = 0; i < len; i += 3) {
        unsigned int a = src[i];
        unsigned int b = (i+1 < len) ? src[i+1] : 0;
        unsigned int c = (i+2 < len) ? src[i+2] : 0;
        unsigned int triple = (a << 16) | (b << 8) | c;
        zz_str_ptr(out)[j++] = tbl[(triple >> 18) & 0x3F];
        zz_str_ptr(out)[j++] = tbl[(triple >> 12) & 0x3F];
        zz_str_ptr(out)[j++] = (i+1 < len) ? tbl[(triple >> 6) & 0x3F] : '=';
        zz_str_ptr(out)[j++] = (i+2 < len) ? tbl[triple & 0x3F] : '=';
    }
    zz_str_ptr(out)[j] = '\0';
    out->len = j;
    return (zz_value){ZZ_STR, {.s = out}};
}

// encoding.base64_decode(s) → Result<str>
zz_value zz_encoding_base64_decode(zz_value s, int *err) {
    if (s.tag != ZZ_STR)
        return zz_variant_err(zz_str_static("base64 decode error: expected string"));
    static const unsigned char tbl[256] = {
        ['A']=0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,
        ['a']=26,27,28,29,30,31,32,33,34,35,36,37,38,39,40,41,42,43,44,45,46,47,48,49,50,51,
        ['0']=52,53,54,55,56,57,58,59,60,61,
        ['+']=62, ['/']=63
    };
    const char *src = zz_str_cptr(s.s);
    size_t len = s.s->len;
    // Remove padding.
    while (len > 0 && src[len-1] == '=') len--;
    // Validate length: base64 (without padding) length must be multiple of 4
    // or the last group may be shorter (2 or 3 chars for 1 or 2 output bytes).
    if (len % 4 != 0 && len % 4 != 2 && len % 4 != 3)
        return zz_variant_err(zz_str_static("base64 decode error: Invalid padding"));
    // Validate characters. Mirror the base64 crate's error:
    // `base64 decode error: Invalid symbol <byte>, offset <offset>.`
    for (size_t i = 0; i < len; i++) {
        unsigned char c = (unsigned char)src[i];
        if (tbl[c] == 0 && c != 'A') {
            char msg[64];
            snprintf(msg, sizeof(msg), "base64 decode error: Invalid symbol %u, offset %zu.",
                     c, i);
            return zz_variant_err(zz_str_new(msg, strlen(msg)));
        }
    }
    size_t out_len = len * 3 / 4;
    zz_str *out = str_alloc(out_len);
    size_t j = 0;
    for (size_t i = 0; i < len; i += 4) {
        unsigned int a = tbl[(unsigned char)src[i]];
        unsigned int b = (i+1 < len) ? tbl[(unsigned char)src[i+1]] : 0;
        unsigned int c = (i+2 < len) ? tbl[(unsigned char)src[i+2]] : 0;
        unsigned int d = (i+3 < len) ? tbl[(unsigned char)src[i+3]] : 0;
        unsigned int triple = (a << 18) | (b << 12) | (c << 6) | d;
        if (j < out_len) zz_str_ptr(out)[j++] = (triple >> 16) & 0xFF;
        if (j < out_len) zz_str_ptr(out)[j++] = (triple >> 8) & 0xFF;
        if (j < out_len) zz_str_ptr(out)[j++] = triple & 0xFF;
    }
    zz_str_ptr(out)[j] = '\0';
    out->len = j;
    return zz_variant_ok((zz_value){ZZ_STR, {.s = out}});
}

// encoding.hex_encode(data) → hex string. Lookup table instead of
// snprintf("%02x") per byte: ~10x faster, no per-byte formatting overhead.
zz_value zz_encoding_hex_encode(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) return zz_str_static("");
    static const char hex[] = "0123456789abcdef";
    const unsigned char *d = (const unsigned char *)zz_str_cptr(s.s);
    size_t len = s.s->len;
    char *hex_out = (char *)malloc(len * 2 + 1);
    if (!hex_out) return zz_str_static("");
    for (size_t i = 0; i < len; i++) {
        unsigned char b = d[i];
        hex_out[i * 2] = hex[b >> 4];
        hex_out[i * 2 + 1] = hex[b & 0x0f];
    }
    hex_out[len * 2] = '\0';
    return zz_str_owned(hex_out);
}

// encoding.hex_decode(hex_str) → .ok(data) or .err(str). Lookup table
// instead of strtoul per byte pair: ~5x faster, no per-pair parsing.
zz_value zz_encoding_hex_decode(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR)
        return zz_variant_err(zz_str_static("expected string"));
    static const signed char hex_val[256] = {
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        0,  1,  2,  3,  4,  5,  6,  7,  8,  9,  -1, -1, -1, -1, -1, -1,
        -1, 10, 11, 12, 13, 14, 15, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, 10, 11, 12, 13, 14, 15, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
        -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
    };
    size_t len = s.s->len;
    if (len % 2 != 0)
        return zz_variant_err(zz_str_static("hex decode error: odd-length hex string"));
    const unsigned char *src = (const unsigned char *)zz_str_cptr(s.s);
    char *out = (char *)malloc(len / 2 + 1);
    if (!out) return zz_variant_err(zz_str_static("out of memory"));
    for (size_t i = 0; i < len; i += 2) {
        signed char hi = hex_val[src[i]];
        signed char lo = hex_val[src[i + 1]];
        if (hi < 0 || lo < 0)
            return zz_variant_err(zz_str_static("hex decode error: invalid digit found in string"));
        out[i / 2] = (char)((hi << 4) | lo);
    }
    out[len / 2] = '\0';
    return zz_variant_ok(zz_str_new(out, len / 2));
}

// =====================================================================
//  HTTP client — libcurl-based implementation
// =====================================================================

// curl/sqlite3 are optional: plain programs build with
// `-DZZ_HAS_CURL=0 -DZZ_HAS_SQLITE3=0` so they need no dev headers at
// all. The `#else` stubs keep the native symbol table complete (the VM
// adapter shape) and report a clear error if a program reaches an
// HTTP-client native that this build did not link.
#if ZZ_HAS_CURL
// Helper struct for curl body accumulation (avoids flexible-array-member issues)
typedef struct {
    char *data;
    size_t cap;
    size_t len;
} curl_buf;

// Callback for curl to write response body into a growing memory buffer.
static size_t curl_write_cb(void *data, size_t size, size_t nmemb, void *userp) {
    size_t realsize = size * nmemb;
    curl_buf *buf = (curl_buf *)userp;
    size_t new_len = buf->len + realsize;
    if (buf->cap <= new_len) {
        size_t new_cap = buf->cap == 0 ? 256 : buf->cap * 2;
        while (new_cap < new_len + 1) new_cap *= 2;
        buf->data = (char *)realloc(buf->data, new_cap);
        buf->cap = new_cap;
    }
    memcpy(buf->data + buf->len, data, realsize);
    buf->len = new_len;
    buf->data[buf->len] = '\0';
    return realsize;
}

// Callback for curl to read headers into a dict.
static size_t curl_header_cb(void *data, size_t size, size_t nmemb, void *userp) {
    size_t realsize = size * nmemb;
    const char *line = (const char *)data;
    const char *colon = strchr(line, ':');
    if (!colon || colon >= line + realsize) return realsize;

    size_t key_len = colon - line;
    const char *val = colon + 1;
    while (*val == ' ' || *val == '\t') val++;
    size_t val_len = realsize - (val - line);
    if (val_len > 0 && val[val_len-1] == '\r') val_len--;
    if (val_len > 0 && val[val_len-1] == '\n') val_len--;

    zz_value *hdrs_val = (zz_value *)userp;
    if (hdrs_val->tag != ZZ_DICT) return realsize;

    zz_str *key = str_alloc(key_len);
    memcpy(zz_str_ptr(key), line, key_len);
    zz_str_ptr(key)[key_len] = '\0';
    key->len = key_len;

    zz_str *value_str = str_alloc(val_len);
    memcpy(zz_str_ptr(value_str), val, val_len);
    zz_str_ptr(value_str)[val_len] = '\0';
    value_str->len = val_len;

    zz_dict_set(hdrs_val->dict, (zz_value){ZZ_STR, {.s = key}}, (zz_value){ZZ_STR, {.s = value_str}});
    return realsize;
}

// Shared client perform for fetch/post_json: method already validated,
// timeout_ms > 0. `body`/`body_len` may be NULL/0 (no request body).
// Returns a Result of the 5-field response object (see http_response_new).
// Forward: defined with the other verb clients below.
zz_value zz_http_post(zz_value url, zz_value body, zz_value headers, int *err);
static zz_value http_client_perform(const char *method, const char *url, size_t url_len,
        zz_value headers, const unsigned char *body, size_t body_len,
        long timeout_ms, int insecure, const char *label, int *err) {
    CURL *curl = curl_easy_init();
    if (!curl) { *err = 1; return zz_variant_err(zz_str_static("http client: curl_easy_init failed")); }

    curl_buf body_buf = {0};
    zz_value headers_dict = zz_dict_new();

    char *url_c = (char *)malloc(url_len + 1);
    if (!url_c) {
        curl_easy_cleanup(curl);
        zz_release(&headers_dict);
        *err = 1;
        return zz_variant_err(zz_str_static("http client: out of memory"));
    }
    memcpy(url_c, url, url_len);
    url_c[url_len] = '\0';
    curl_easy_setopt(curl, CURLOPT_URL, url_c);
    // Custom request covers every verb uniformly (GET/POST/PUT/DELETE/PATCH).
    curl_easy_setopt(curl, CURLOPT_CUSTOMREQUEST, method);

    // Insecure mode: disable TLS certificate verification (self-signed /
    // test fixtures only — never use for production traffic).
    if (insecure) {
        curl_easy_setopt(curl, CURLOPT_SSL_VERIFYPEER, 0L);
        curl_easy_setopt(curl, CURLOPT_SSL_VERIFYHOST, 0L);
    }
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, curl_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &body_buf);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, curl_header_cb);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &headers_dict);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT_MS, timeout_ms);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    if (body && body_len > 0) {
        curl_easy_setopt(curl, CURLOPT_POSTFIELDS, (const char *)body);
        curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)body_len);
    }

    struct curl_slist *header_list = NULL;
    if (headers.tag == ZZ_DICT && headers.dict && headers.dict->len > 0) {
        for (size_t i = 0; i < headers.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&headers.dict->entries[i]);
            zz_value *v = &headers.dict->entries[i].val;
            if (k && v->tag == ZZ_STR) {
                size_t hlen = k->len + 2 + v->s->len;
                char *h = (char *)malloc(hlen + 1);
                if (!h) continue;
                memcpy(h, zz_str_cptr(k), k->len);
                h[k->len] = ':';
                h[k->len + 1] = ' ';
                memcpy(h + k->len + 2, zz_str_cptr(v->s), v->s->len);
                h[k->len + 2 + v->s->len] = '\0';
                header_list = curl_slist_append(header_list, h);
                free(h);
            }
        }
        if (header_list) curl_easy_setopt(curl, CURLOPT_HTTPHEADER, header_list);
    }

    CURLcode res = curl_easy_perform(curl);
    free(url_c);
    if (header_list) curl_slist_free_all(header_list);

    if (res != CURLE_OK) {
        char errbuf[256];
        snprintf(errbuf, sizeof errbuf, "%s: %s", label, curl_easy_strerror(res));
        curl_easy_cleanup(curl);
        if (body_buf.data) free(body_buf.data);
        zz_release(&headers_dict);
        // A refused/unreachable host is a recoverable `.err` result (caught
        // by `.err()`/`match`), not a fatal arg violation — leave `*err` clear
        // so `zz_call_native*` does not abort and the error value propagates.
        *err = 0;
        return zz_variant_err(zz_str_static(errbuf));
    }

    long http_code = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &http_code);
    curl_easy_cleanup(curl);

    zz_str *body_str;
    if (body_buf.data && body_buf.len > 0) {
        body_str = str_alloc(body_buf.len);
        if (!body_str) {
            free(body_buf.data);
            zz_release(&headers_dict);
            *err = 1;
            return zz_variant_err(zz_str_static("http client: out of memory"));
        }
        memcpy(zz_str_ptr(body_str), body_buf.data, body_buf.len);
        zz_str_ptr(body_str)[body_buf.len] = '\0';
        free(body_buf.data);
    } else {
        body_str = str_alloc(0);
        if (!body_str) {
            zz_release(&headers_dict);
            *err = 1;
            return zz_variant_err(zz_str_static("http client: out of memory"));
        }
    }

    zz_value resp = http_response_new(http_code, body_str, headers_dict);
    zz_release(&headers_dict);
    return zz_variant_ok(resp);
}

// http.fetch(url, method, headers, body, timeout_ms) → .ok(HttpResponse) or .err(str)
zz_value zz_http_fetch(zz_value url, zz_value method, zz_value headers, zz_value body, zz_value timeout_ms, int *err) {
    *err = 0;
    if (url.tag != ZZ_STR || !url.s) { *err = 1; return zz_variant_err(zz_str_static("http.fetch: url must be a string")); }
    if (method.tag != ZZ_STR || !method.s) { *err = 1; return zz_variant_err(zz_str_static("http.fetch: method must be a string")); }
    const char *m = zz_str_cptr(method.s);
    size_t mlen = method.s->len;
    char up[16];
    const char *verb = NULL;
    if (mlen < sizeof up) {
        for (size_t i = 0; i < mlen; i++) {
            char c = m[i];
            up[i] = (c >= 'a' && c <= 'z') ? (char)(c - 32) : c;
        }
        up[mlen] = '\0';
        if ((mlen == 3 && memcmp(up, "GET", 3) == 0) ||
            (mlen == 4 && memcmp(up, "POST", 4) == 0) ||
            (mlen == 3 && memcmp(up, "PUT", 3) == 0) ||
            (mlen == 6 && memcmp(up, "DELETE", 6) == 0) ||
            (mlen == 5 && memcmp(up, "PATCH", 5) == 0)) {
            verb = up;
        }
    }
    if (!verb) {
        *err = 1;
        return zz_variant_err(zz_str_static("http.fetch: unknown method (expected GET, POST, PUT, DELETE or PATCH)"));
    }
    long toms = (timeout_ms.tag == ZZ_INT && timeout_ms.i > 0) ? (long)timeout_ms.i : -1;
    if (toms < 0) {
        *err = 1;
        return zz_variant_err(zz_str_static("http.fetch: timeout_ms must be a positive int"));
    }
    const unsigned char *bdata = NULL;
    size_t blen = 0;
    if (body.tag == ZZ_STR && body.s) {
        bdata = (const unsigned char *)zz_str_cptr(body.s);
        blen = body.s->len;
    } else if (body.tag == ZZ_BYTES && body.bytes) {
        bdata = body.bytes->buf->data + body.bytes->off;
        blen = body.bytes->len;
    } else if (body.tag != ZZ_STR) {
        *err = 1;
        return zz_variant_err(zz_str_static("http.fetch: body must be a string or bytes"));
    }
    // `verb` aliases the stack buffer `up` — copy it: perform only reads it.
    char verb_copy[16];
    memcpy(verb_copy, verb, mlen + 1);
    return http_client_perform(verb_copy, zz_str_cptr(url.s), url.s->len,
        headers, bdata, blen, toms, 0, "http.fetch", err);
}

// http.fetch_insecure(url, method?, headers?, body?, timeout_ms?) → .ok(HttpResponse) or .err(str)
// Same as fetch but with TLS certificate verification disabled (self-signed
// / test fixtures only). Mirrors the VM's insecure_client().
zz_value zz_http_fetch_insecure(zz_value url, zz_value method, zz_value headers,
                                zz_value body, zz_value timeout_ms, int *err) {
    *err = 0;
    if (url.tag != ZZ_STR || !url.s) { *err = 1; return zz_variant_err(zz_str_static("http.fetch_insecure: url must be a string")); }
    if (method.tag != ZZ_STR || !method.s) { *err = 1; return zz_variant_err(zz_str_static("http.fetch_insecure: method must be a string")); }
    const char *m = zz_str_cptr(method.s);
    size_t mlen = method.s->len;
    char up[16];
    const char *verb = NULL;
    if (mlen < sizeof up) {
        for (size_t i = 0; i < mlen; i++) {
            char c = m[i];
            up[i] = (c >= 'a' && c <= 'z') ? (char)(c - 32) : c;
        }
        up[mlen] = '\0';
        if ((mlen == 3 && memcmp(up, "GET", 3) == 0) ||
            (mlen == 4 && memcmp(up, "POST", 4) == 0) ||
            (mlen == 3 && memcmp(up, "PUT", 3) == 0) ||
            (mlen == 6 && memcmp(up, "DELETE", 6) == 0) ||
            (mlen == 5 && memcmp(up, "PATCH", 5) == 0)) {
            verb = up;
        }
    }
    if (!verb) {
        *err = 1;
        return zz_variant_err(zz_str_static("http.fetch_insecure: unknown method (expected GET, POST, PUT, DELETE or PATCH)"));
    }
    long toms = (timeout_ms.tag == ZZ_INT && timeout_ms.i > 0) ? (long)timeout_ms.i : -1;
    if (toms < 0) {
        *err = 1;
        return zz_variant_err(zz_str_static("http.fetch_insecure: timeout_ms must be a positive int"));
    }
    const unsigned char *bdata = NULL;
    size_t blen = 0;
    if (body.tag == ZZ_STR && body.s) {
        bdata = (const unsigned char *)zz_str_cptr(body.s);
        blen = body.s->len;
    } else if (body.tag == ZZ_BYTES && body.bytes) {
        bdata = body.bytes->buf->data + body.bytes->off;
        blen = body.bytes->len;
    } else if (body.tag != ZZ_STR) {
        *err = 1;
        return zz_variant_err(zz_str_static("http.fetch_insecure: body must be a string or bytes"));
    }
    char verb_copy[16];
    memcpy(verb_copy, verb, mlen + 1);
    return http_client_perform(verb_copy, zz_str_cptr(url.s), url.s->len,
        headers, bdata, blen, toms, 1, "http.fetch_insecure", err);
}

// http.post_json(url, body, headers) → .ok(HttpResponse) or .err(str)
// Serializes any value to JSON, defaults Content-Type when absent, POSTs it.
zz_value zz_http_post_json(zz_value url, zz_value body, zz_value headers, int *err) {
    char *text = json_to_cstr(body);
    if (!text) {
        *err = 1;
        return zz_variant_err(zz_str_static("http.post_json: could not serialize body"));
    }
    zz_value hdrs = zz_dict_new();
    if (headers.tag == ZZ_DICT && headers.dict) {
        for (size_t i = 0; i < headers.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&headers.dict->entries[i]);
            zz_value v = headers.dict->entries[i].val;
            if (k && v.tag == ZZ_STR) {
                zz_dict_set(hdrs.dict, (zz_value){ZZ_STR, {.s = k}}, zz_clone(v));
            }
        }
    }
    int has_ct = 0;
    if (hdrs.tag == ZZ_DICT && hdrs.dict) {
        for (size_t i = 0; i < hdrs.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&hdrs.dict->entries[i]);
            if (k && k->len == 12) {
                char low[12];
                for (size_t j = 0; j < 12; j++) {
                    char c = zz_str_cptr(k)[j];
                    low[j] = (c >= 'A' && c <= 'Z') ? (char)(c + 32) : c;
                }
                if (memcmp(low, "content-type", 12) == 0) { has_ct = 1; break; }
            }
        }
    }
    if (!has_ct) {
        zz_str *ck = str_alloc(12);
        zz_str *cv = str_alloc(16);
        if (!ck || !cv) {
            free(text);
            zz_release(&hdrs);
            *err = 1;
            return zz_variant_err(zz_str_static("http.post_json: out of memory"));
        }
        memcpy(zz_str_ptr(ck), "Content-Type", 12);
        zz_str_ptr(ck)[12] = '\0';
        memcpy(zz_str_ptr(cv), "application/json", 16);
        zz_str_ptr(cv)[16] = '\0';
        zz_dict_set(hdrs.dict, (zz_value){ZZ_STR, {.s = ck}}, (zz_value){ZZ_STR, {.s = cv}});
    }
    zz_str *bs = str_alloc(strlen(text));
    if (!bs) {
        free(text);
        zz_release(&hdrs);
        *err = 1;
        return zz_variant_err(zz_str_static("http.post_json: out of memory"));
    }
    memcpy(zz_str_ptr(bs), text, strlen(text));
    zz_str_ptr(bs)[strlen(text)] = '\0';
    free(text);
    zz_value out = zz_http_post(url, (zz_value){ZZ_STR, {.s = bs}}, hdrs, err);
    zz_release(&hdrs);
    return out;
}

// http.get(url, headers) → .ok(HttpResponse) or .err(str)
zz_value zz_http_get(zz_value url, zz_value headers, int *err) {
    if (url.tag != ZZ_STR) { *err = 1; return zz_variant_err(zz_str_static("http.get: url must be string")); }
    *err = 0;

    CURL *curl = curl_easy_init();
    if (!curl) { *err = 1; return zz_variant_err(zz_str_static("http.get: curl_easy_init failed")); }

    curl_buf body_buf = {0};
    zz_value headers_dict = zz_dict_new();

    curl_easy_setopt(curl, CURLOPT_URL, (char *)zz_str_cptr(url.s));
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, curl_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &body_buf);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, curl_header_cb);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &headers_dict);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 30L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    struct curl_slist *header_list = NULL;
    if (headers.tag == ZZ_DICT && headers.dict && headers.dict->len > 0) {
        for (size_t i = 0; i < headers.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&headers.dict->entries[i]);
            zz_value *v = &headers.dict->entries[i].val;
            if (k && v->tag == ZZ_STR) {
                // NOTE: no trailing CRLF — curl treats a trailing CRLF as an
                // empty header line, which terminates the header block early
                // and swallows the request body into the headers.
                size_t hlen = k->len + 2 + v->s->len;
                char *h = (char *)malloc(hlen + 1);
                memcpy(h, zz_str_cptr(k), k->len);
                h[k->len] = ':';
                h[k->len + 1] = ' ';
                memcpy(h + k->len + 2, zz_str_cptr(v->s), v->s->len);
                h[k->len + 2 + v->s->len] = '\0';
                header_list = curl_slist_append(header_list, h);
                free(h);
            }
        }
        if (header_list) curl_easy_setopt(curl, CURLOPT_HTTPHEADER, header_list);
    }

    CURLcode res = curl_easy_perform(curl);
    if (header_list) curl_slist_free_all(header_list);

    if (res != CURLE_OK) {
        char errbuf[256];
        snprintf(errbuf, sizeof(errbuf), "http.get: %s", curl_easy_strerror(res));
        curl_easy_cleanup(curl);
        if (body_buf.data) free(body_buf.data);
        zz_release(&headers_dict);
        *err = 1;
        return zz_variant_err(zz_str_static(errbuf));
    }

    long http_code = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &http_code);
    curl_easy_cleanup(curl);

    // Adopt body_buf into a proper zz_str
    zz_str *body_str;
    if (body_buf.data && body_buf.len > 0) {
        body_str = str_alloc(body_buf.len);
        memcpy(zz_str_ptr(body_str), body_buf.data, body_buf.len);
        zz_str_ptr(body_str)[body_buf.len] = '\0';
        free(body_buf.data);
    } else {
        body_str = str_alloc(0);
    }

    // Build response object
    const char *field_names_str[] = {"status", "body", "headers", "text", "json"};
    zz_value field_names[5];
    for (int i = 0; i < 5; i++) {
        field_names[i] = zz_str_static(field_names_str[i]);
    }
    zz_value resp_val = zz_object_new("http.response", field_names, 5);
    zz_object_set_field(&resp_val, "status", (zz_value){ZZ_INT, {.i = http_code}});
    zz_object_set_field(&resp_val, "body", (zz_value){ZZ_STR, {.s = body_str}});
    zz_object_set_field(&resp_val, "text", (zz_value){ZZ_STR, {.s = body_str}});
    zz_object_set_field(&resp_val, "headers", zz_clone(headers_dict));

    zz_object_set_field(&resp_val, "json", http_json_field(body_str));

    zz_release(&headers_dict);
    return zz_variant_ok(resp_val);
}

// http.delete(url, headers) → .ok(HttpResponse) or .err(str)
// Mirrors zz_http_get with CURLOPT_CUSTOMREQUEST "DELETE" (no body).
zz_value zz_http_delete(zz_value url, zz_value headers, int *err) {
    if (url.tag != ZZ_STR) { *err = 1; return zz_variant_err(zz_str_static("http.delete: url must be string")); }
    *err = 0;

    CURL *curl = curl_easy_init();
    if (!curl) { *err = 1; return zz_variant_err(zz_str_static("http.delete: curl_easy_init failed")); }

    curl_buf body_buf = {0};
    zz_value headers_dict = zz_dict_new();

    curl_easy_setopt(curl, CURLOPT_URL, (char *)zz_str_cptr(url.s));
    curl_easy_setopt(curl, CURLOPT_CUSTOMREQUEST, "DELETE");
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, curl_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &body_buf);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, curl_header_cb);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &headers_dict);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 30L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    struct curl_slist *header_list = NULL;
    if (headers.tag == ZZ_DICT && headers.dict && headers.dict->len > 0) {
        for (size_t i = 0; i < headers.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&headers.dict->entries[i]);
            zz_value *v = &headers.dict->entries[i].val;
            if (k && v->tag == ZZ_STR) {
                size_t hlen = k->len + 2 + v->s->len;
                char *h = (char *)malloc(hlen + 1);
                memcpy(h, zz_str_cptr(k), k->len);
                h[k->len] = ':';
                h[k->len + 1] = ' ';
                memcpy(h + k->len + 2, zz_str_cptr(v->s), v->s->len);
                h[k->len + 2 + v->s->len] = '\0';
                header_list = curl_slist_append(header_list, h);
                free(h);
            }
        }
        if (header_list) curl_easy_setopt(curl, CURLOPT_HTTPHEADER, header_list);
    }

    CURLcode res = curl_easy_perform(curl);
    if (header_list) curl_slist_free_all(header_list);

    if (res != CURLE_OK) {
        char errbuf[256];
        snprintf(errbuf, sizeof(errbuf), "http.delete: %s", curl_easy_strerror(res));
        curl_easy_cleanup(curl);
        if (body_buf.data) free(body_buf.data);
        zz_release(&headers_dict);
        // A refused/unreachable host is a recoverable `.err` result (caught
        // by `.err()`/`match`), not a fatal arg violation — leave `*err`
        // clear so `zz_call_native*` does not abort and the error value
        // propagates, mirroring `http_client_perform` (used by `fetch`).
        *err = 0;
        return zz_variant_err(zz_str_static(errbuf));
    }

    long http_code = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &http_code);
    curl_easy_cleanup(curl);

    zz_str *body_str;
    if (body_buf.data && body_buf.len > 0) {
        body_str = str_alloc(body_buf.len);
        memcpy(zz_str_ptr(body_str), body_buf.data, body_buf.len);
        zz_str_ptr(body_str)[body_buf.len] = '\0';
        free(body_buf.data);
    } else {
        body_str = str_alloc(0);
    }

    const char *field_names_str[] = {"status", "body", "headers", "text", "json"};
    zz_value field_names[5];
    for (int i = 0; i < 5; i++) {
        field_names[i] = zz_str_static(field_names_str[i]);
    }
    zz_value resp_val = zz_object_new("http.response", field_names, 5);
    zz_object_set_field(&resp_val, "status", (zz_value){ZZ_INT, {.i = http_code}});
    zz_object_set_field(&resp_val, "body", (zz_value){ZZ_STR, {.s = body_str}});
    zz_object_set_field(&resp_val, "text", (zz_value){ZZ_STR, {.s = body_str}});
    zz_object_set_field(&resp_val, "headers", zz_clone(headers_dict));

    zz_object_set_field(&resp_val, "json", http_json_field(body_str));

    zz_release(&headers_dict);
    return zz_variant_ok(resp_val);
}

// http.put(url, body, headers) → .ok(HttpResponse) or .err(str)
// Mirrors zz_http_post with CURLOPT_CUSTOMREQUEST "PUT".
zz_value zz_http_put(zz_value url, zz_value body, zz_value headers, int *err) {
    if (url.tag != ZZ_STR) { *err = 1; return zz_variant_err(zz_str_static("http.put: url must be string")); }
    *err = 0;

    CURL *curl = curl_easy_init();
    if (!curl) { *err = 1; return zz_variant_err(zz_str_static("http.put: curl_easy_init failed")); }

    curl_buf body_buf = {0};
    zz_value headers_dict = zz_dict_new();

    curl_easy_setopt(curl, CURLOPT_URL, (char *)zz_str_cptr(url.s));
    curl_easy_setopt(curl, CURLOPT_CUSTOMREQUEST, "PUT");
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, curl_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &body_buf);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, curl_header_cb);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &headers_dict);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 30L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    if (body.tag == ZZ_STR && body.s && body.s->len > 0) {
        curl_easy_setopt(curl, CURLOPT_POSTFIELDS, (char *)zz_str_cptr(body.s));
        curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)body.s->len);
    }

    struct curl_slist *header_list = NULL;
    if (headers.tag == ZZ_DICT && headers.dict && headers.dict->len > 0) {
        for (size_t i = 0; i < headers.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&headers.dict->entries[i]);
            zz_value *v = &headers.dict->entries[i].val;
            if (k && v->tag == ZZ_STR) {
                size_t hlen = k->len + 2 + v->s->len;
                char *h = (char *)malloc(hlen + 1);
                memcpy(h, zz_str_cptr(k), k->len);
                h[k->len] = ':';
                h[k->len + 1] = ' ';
                memcpy(h + k->len + 2, zz_str_cptr(v->s), v->s->len);
                h[k->len + 2 + v->s->len] = '\0';
                header_list = curl_slist_append(header_list, h);
                free(h);
            }
        }
        if (header_list) curl_easy_setopt(curl, CURLOPT_HTTPHEADER, header_list);
    }

    CURLcode res = curl_easy_perform(curl);
    if (header_list) curl_slist_free_all(header_list);

    if (res != CURLE_OK) {
        char errbuf[256];
        snprintf(errbuf, sizeof(errbuf), "http.put: %s", curl_easy_strerror(res));
        curl_easy_cleanup(curl);
        if (body_buf.data) free(body_buf.data);
        zz_release(&headers_dict);
        // A refused/unreachable host is a recoverable `.err` result — leave
        // `*err` clear so `zz_call_native*` does not abort and the error
        // value propagates, mirroring `http_client_perform`.
        *err = 0;
        return zz_variant_err(zz_str_static(errbuf));
    }

    long http_code = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &http_code);
    curl_easy_cleanup(curl);

    zz_str *body_str;
    if (body_buf.data && body_buf.len > 0) {
        body_str = str_alloc(body_buf.len);
        memcpy(zz_str_ptr(body_str), body_buf.data, body_buf.len);
        zz_str_ptr(body_str)[body_buf.len] = '\0';
        free(body_buf.data);
    } else {
        body_str = str_alloc(0);
    }

    const char *field_names_str[] = {"status", "body", "headers", "text", "json"};
    zz_value field_names[5];
    for (int i = 0; i < 5; i++) {
        field_names[i] = zz_str_static(field_names_str[i]);
    }
    zz_value resp_val = zz_object_new("http.response", field_names, 5);
    zz_object_set_field(&resp_val, "status", (zz_value){ZZ_INT, {.i = http_code}});
    zz_object_set_field(&resp_val, "body", (zz_value){ZZ_STR, {.s = body_str}});
    zz_object_set_field(&resp_val, "text", (zz_value){ZZ_STR, {.s = body_str}});
    zz_object_set_field(&resp_val, "headers", zz_clone(headers_dict));

    zz_object_set_field(&resp_val, "json", http_json_field(body_str));

    zz_release(&headers_dict);
    return zz_variant_ok(resp_val);
}

// http.post(url, body, headers) → .ok(HttpResponse) or .err(str)
zz_value zz_http_post(zz_value url, zz_value body, zz_value headers, int *err) {
    if (url.tag != ZZ_STR) { *err = 1; return zz_variant_err(zz_str_static("http.post: url must be string")); }
    *err = 0;

    CURL *curl = curl_easy_init();
    if (!curl) { *err = 1; return zz_variant_err(zz_str_static("http.post: curl_easy_init failed")); }

    curl_buf body_buf = {0};
    zz_value headers_dict = zz_dict_new();

    curl_easy_setopt(curl, CURLOPT_URL, (char *)zz_str_cptr(url.s));
    curl_easy_setopt(curl, CURLOPT_POST, 1L);
    curl_easy_setopt(curl, CURLOPT_WRITEFUNCTION, curl_write_cb);
    curl_easy_setopt(curl, CURLOPT_WRITEDATA, &body_buf);
    curl_easy_setopt(curl, CURLOPT_HEADERFUNCTION, curl_header_cb);
    curl_easy_setopt(curl, CURLOPT_HEADERDATA, &headers_dict);
    curl_easy_setopt(curl, CURLOPT_FOLLOWLOCATION, 1L);
    curl_easy_setopt(curl, CURLOPT_TIMEOUT, 30L);
    curl_easy_setopt(curl, CURLOPT_NOSIGNAL, 1L);

    if (body.tag == ZZ_STR && body.s && body.s->len > 0) {
        curl_easy_setopt(curl, CURLOPT_POSTFIELDS, (char *)zz_str_cptr(body.s));
        // Explicit size: CURLOPT_POSTFIELDS alone uses strlen(), which is
        // wrong if the payload ever contains NUL bytes.
        curl_easy_setopt(curl, CURLOPT_POSTFIELDSIZE, (long)body.s->len);
    }

    struct curl_slist *header_list = NULL;
    if (headers.tag == ZZ_DICT && headers.dict && headers.dict->len > 0) {
        for (size_t i = 0; i < headers.dict->len; i++) {
            zz_str *k = zz_dict_key_str(&headers.dict->entries[i]);
            zz_value *v = &headers.dict->entries[i].val;
            if (k && v->tag == ZZ_STR) {
                // NOTE: no trailing CRLF — curl treats a trailing CRLF as an
                // empty header line, which terminates the header block early
                // and swallows the request body into the headers.
                size_t hlen = k->len + 2 + v->s->len;
                char *h = (char *)malloc(hlen + 1);
                memcpy(h, zz_str_cptr(k), k->len);
                h[k->len] = ':';
                h[k->len + 1] = ' ';
                memcpy(h + k->len + 2, zz_str_cptr(v->s), v->s->len);
                h[k->len + 2 + v->s->len] = '\0';
                header_list = curl_slist_append(header_list, h);
                free(h);
            }
        }
        if (header_list) curl_easy_setopt(curl, CURLOPT_HTTPHEADER, header_list);
    }

    CURLcode res = curl_easy_perform(curl);
    if (header_list) curl_slist_free_all(header_list);

    if (res != CURLE_OK) {
        char errbuf[256];
        snprintf(errbuf, sizeof(errbuf), "http.post: %s", curl_easy_strerror(res));
        curl_easy_cleanup(curl);
        if (body_buf.data) free(body_buf.data);
        zz_release(&headers_dict);
        // A refused/unreachable host is a recoverable `.err` result — leave
        // `*err` clear so `zz_call_native*` does not abort and the error
        // value propagates, mirroring `http_client_perform`.
        *err = 0;
        return zz_variant_err(zz_str_static(errbuf));
    }

    long http_code = 0;
    curl_easy_getinfo(curl, CURLINFO_RESPONSE_CODE, &http_code);
    curl_easy_cleanup(curl);

    zz_str *body_str;
    if (body_buf.data && body_buf.len > 0) {
        body_str = str_alloc(body_buf.len);
        memcpy(zz_str_ptr(body_str), body_buf.data, body_buf.len);
        zz_str_ptr(body_str)[body_buf.len] = '\0';
        free(body_buf.data);
    } else {
        body_str = str_alloc(0);
    }

    const char *field_names_str[] = {"status", "body", "headers", "text", "json"};
    zz_value field_names[5];
    for (int i = 0; i < 5; i++) {
        field_names[i] = zz_str_static(field_names_str[i]);
    }
    zz_value resp_val = zz_object_new("http.response", field_names, 5);
    zz_object_set_field(&resp_val, "status", (zz_value){ZZ_INT, {.i = http_code}});
    zz_object_set_field(&resp_val, "body", (zz_value){ZZ_STR, {.s = body_str}});
    zz_object_set_field(&resp_val, "text", (zz_value){ZZ_STR, {.s = body_str}});
    zz_object_set_field(&resp_val, "headers", zz_clone(headers_dict));

    zz_object_set_field(&resp_val, "json", http_json_field(body_str));

    zz_release(&headers_dict);
    return zz_variant_ok(resp_val);
}

#else // !ZZ_HAS_CURL — HTTP client stubs (no libcurl at build or run time)

static zz_value zz_http_no_curl(int *err) {
    *err = 1;
    return zz_variant_err(zz_str_static(
        "http client: built without curl support (ZZ_HAS_CURL=0)"));
}

zz_value zz_http_fetch(zz_value url, zz_value method, zz_value headers,
                       zz_value body, zz_value timeout_ms, int *err) {
    (void)url; (void)method; (void)headers; (void)body; (void)timeout_ms;
    return zz_http_no_curl(err);
}

zz_value zz_http_get(zz_value url, zz_value headers, int *err) {
    (void)url; (void)headers;
    return zz_http_no_curl(err);
}

zz_value zz_http_delete(zz_value url, zz_value headers, int *err) {
    (void)url; (void)headers;
    return zz_http_no_curl(err);
}
zz_value zz_http_post(zz_value url, zz_value body, zz_value headers, int *err) {
    (void)url; (void)body; (void)headers;
    return zz_http_no_curl(err);
}
zz_value zz_http_put(zz_value url, zz_value body, zz_value headers, int *err) {
    (void)url; (void)body; (void)headers;
    return zz_http_no_curl(err);
}

zz_value zz_http_post_json(zz_value url, zz_value json, zz_value headers, int *err) {
    (void)url; (void)json; (void)headers;
    return zz_http_no_curl(err);
}

#endif // ZZ_HAS_CURL

// http.response.status(response) → int
zz_value zz_http_response_status(zz_value resp, int *err) {
    (void)err;
    return zz_object_get_field(&resp, "status");
}

// http.response.text(response) → str
zz_value zz_http_response_text(zz_value resp, int *err) {
    (void)err;
    return zz_object_get_field(&resp, "text");
}

// http.response.json(response) → parsed body JSON, or .err on parse
// failure. Re-parses the body at call time exactly like the VM's
// http_response_json (the stored "json" field is bare-or-unit).
zz_value zz_http_response_json(zz_value resp, int *err) {
    (void)err;
    zz_value b = zz_object_get_field(&resp, "body");
    zz_value ret = http_parse_body_json(b);
    zz_release(&b);
    return ret;
}

// http.response.headers(response) → dict
zz_value zz_http_response_headers(zz_value resp, int *err) {
    (void)err;
    return zz_object_get_field(&resp, "headers");
}

