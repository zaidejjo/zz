// ZZ native runtime — core string manipulation routines.
//
// String interning, heap/arena string construction, concatenation
// shims, formatting, and the str.* natives.
#include "runtime.h"

// Display name for a boxed struct: bare type without the module
// namespace (`user.User` → `User`), matching the VM's Display.
// Identity (dispatch, conversions) keeps the qualified name;
// only printing shortens.
static const char *zz_object_display_name(const zz_object *o) {
    const char *t = (o && o->type_name) ? o->type_name : "<struct>";
    const char *dot = strrchr(t, '.');
    return dot ? dot + 1 : t;
}


// =====================================================================
//  String interning
//
//  `zz_str_static(literal)` returns a *singleton* for each distinct literal,
//  built lazily on first request. The table is fixed-size and indexed by a
//  32-bit FNV-1a hash of the literal bytes. Collisions fall through to a
//  linear probe. The interned strings are never freed (they live for the
//  process lifetime), so `zz_release` must check the `interned` flag.
//
//  Tradeoffs:
//   - No locks: assumes single-threaded execution (matches zz's native
//     runtime model — there is one `zz_main` running on one thread).
//   - O(1) expected lookup, O(N) in the worst case if the table is full.
//   - Literals share a single pointer, so `==` between two interned
//     literals of the same bytes is a single pointer compare.
#define ZZ_INTERN_BUCKETS 1024
typedef struct {
    const char *src;     // pointer to the C string literal (stable)
    size_t len;
    zz_str *singleton;   // heap-allocated once, freed at process exit (none)
} zz_intern_entry;

// Growable intern table: starts at ZZ_INTERN_BUCKETS and doubles when full,
// so interning stays O(1) even for programs with thousands of literals
// (a fixed 1024-slot table degrades to linear probing once full).
static zz_intern_entry *zz_intern_table = NULL;
static size_t zz_intern_buckets = 0;
static size_t zz_intern_count = 0;  // occupied slots

#define ZZ_INTERN_LOAD_NUM 3
#define ZZ_INTERN_LOAD_DEN 4

static uint32_t fnv1a(const char *s, size_t len);  // defined below

static void zz_intern_grow(void) {
    size_t nb = zz_intern_buckets == 0 ? ZZ_INTERN_BUCKETS : zz_intern_buckets * 2;
    zz_intern_entry *nt = (zz_intern_entry *)calloc(nb, sizeof(zz_intern_entry));
    if (!nt) return; // OOM: stay on current table (still correct, slower)
    size_t mask = nb - 1;
    for (size_t i = 0; i < zz_intern_buckets; i++) {
        if (zz_intern_table[i].src == NULL) continue;
        uint32_t h = fnv1a(zz_intern_table[i].src, zz_intern_table[i].len);
        size_t j = (size_t)h & mask;
        while (nt[j].src != NULL) j = (j + 1) & mask;
        nt[j] = zz_intern_table[i];
    }
    free(zz_intern_table);
    zz_intern_table = nt;
    zz_intern_buckets = nb;
}

// Spawned threads evaluate string literals too, so interning must be
// thread-safe: one mutex around lookup-or-create (first touch per literal
// is rare; steady-state hits are a single locked probe chain).
static zz_mtx_t zz_intern_lock = ZZ_MTX_INIT;

static uint32_t fnv1a(const char *s, size_t len) {
    uint32_t h = 2166136261u;
    for (size_t i = 0; i < len; i++) {
        h ^= (unsigned char)s[i];
        h *= 16777619u;
    }
    return h;
}

static zz_str *intern_lookup_or_create(const char *src, size_t len) {
    zz_mtx_lock(&zz_intern_lock);
    if (zz_intern_table == NULL || (zz_intern_count + 1) * ZZ_INTERN_LOAD_DEN > zz_intern_buckets * ZZ_INTERN_LOAD_NUM) {
        zz_intern_grow();
    }
    uint32_t h = fnv1a(src, len);
    size_t mask = zz_intern_buckets - 1;
    size_t idx = (size_t)h & mask;
    zz_str *found = NULL;
    for (size_t probe = 0; probe < zz_intern_buckets; probe++) {
        size_t i = (idx + probe) & mask;
        zz_intern_entry *e = &zz_intern_table[i];
        if (e->src == NULL) break; // absent — fall through to create below
        if (e->len == len && e->src == src) {
            // Same literal pointer: guaranteed match.
            found = e->singleton;
            break;
        }
        if (e->len == len && memcmp(e->src, src, len) == 0) {
            // Same bytes, different .rodata address (e.g., the same literal
            // duplicated by the compiler or by string concatenation in C).
            found = e->singleton;
            break;
        }
    }
    if (!found) {
        for (size_t probe = 0; probe < zz_intern_buckets; probe++) {
            size_t i = (idx + probe) & mask;
            zz_intern_entry *e = &zz_intern_table[i];
            if (e->src == NULL) {
                zz_str *s = str_alloc(len);
                s->interned = 1;
                s->hash = h;  // cache FNV-1a hash for dict fast path
                memcpy(zz_str_ptr(s), src, len);
                zz_str_ptr(s)[len] = '\0';
                e->src = src;
                e->len = len;
                e->singleton = s;
                found = s;
                zz_intern_count++;
                break;
            }
        }
        if (!found) {
            // Table still full (growth failed on OOM): build an immortal
            // copy but do not cache it — still correct, just slower.
            zz_str *s = str_alloc(len);
            s->interned = 1;
            s->hash = h;
            memcpy(zz_str_ptr(s), src, len);
            zz_str_ptr(s)[len] = '\0';
            found = s;
        }
    }
    zz_mtx_unlock(&zz_intern_lock);
    return found;
}

// ---- string helpers ----------------------------------------------------
// Fast header pool (mimalloc-lite): zz_str headers are a fixed 56 bytes
// and churn heavily in string/alloc benchmarks. A thread-local free-list
// recycles them with O(1) push/pop and zero syscalls on the hot path.
// Heap payload buffers (s->heap) still use malloc/realloc/free.
#define ZZ_STR_SLAB_MAX 256
static __thread zz_str *zz_str_slab = NULL;
static __thread size_t zz_str_slab_len = 0;

// When the slab is empty, allocate headers in blocks to amortize malloc cost.
// Blocks are intentionally leaked (process exit reclaims them) since headers
// adopted into arrays live until array release; recycling them mid-loop isn't
// possible without breaking array ownership.
#define ZZ_STR_BLOCK_SIZE 4096

zz_str *zz_str_header_alloc(void) {
    if (zz_str_slab) {
        zz_str *s = zz_str_slab;
        zz_str_slab = *(zz_str **)s->sso;  // next pointer stashed in sso
        zz_str_slab_len--;
        // Slab-recycled headers may carry stale front/front_cap; reset them.
        s->front = 0;
        s->front_cap = 0;
        return s;
    }
    // Slab empty: allocate a block and chain all but the first into the slab.
    ZZ_STAT_INC(heap_headers);
    zz_str *start = (zz_str *)malloc(ZZ_STR_BLOCK_SIZE * sizeof(zz_str));
    if (!start) {
        fprintf(stderr, "zz: out of memory\n");
        exit(1);
    }
    for (size_t i = 1; i < ZZ_STR_BLOCK_SIZE; i++) {
        *(zz_str **)(start[i].sso) = (i + 1 < ZZ_STR_BLOCK_SIZE)
            ? (zz_str *)&start[i + 1]
            : NULL;
    }
    zz_str_slab = start + 1;
    zz_str_slab_len = ZZ_STR_BLOCK_SIZE - 1;
    // First header's sso was not used for chaining; reset its front fields.
    start->front = 0;
    start->front_cap = 0;
    return start;
}

void zz_str_header_free(zz_str *s) {
    // Always return to the slab (unlimited). Block-allocated headers must
    // never be individually free()d — they're part of a malloc'd block that
    // is reclaimed at process exit. Individually-malloc'd headers accumulate
    // in the slab but are reused on subsequent allocs, keeping steady-state
    // malloc count low.
    *(zz_str **)s->sso = zz_str_slab;
    zz_str_slab = s;
    zz_str_slab_len++;
}

// Allocate a string with at least `need` bytes of payload capacity.
// SSO: if need <= ZZ_SSO_MAX, store inline in s->sso — zero extra alloc.
// Heap: allocate a separate buffer, store pointer in s->heap.
zz_str *str_alloc(size_t need) {
    zz_str *s = zz_str_header_alloc();
    if (!s) {
        fprintf(stderr, "zz: out of memory\n");
        exit(1);
    }
    s->refs = 1;
    s->interned = 0;
    s->mutable = 0;
    s->front = 0;
    s->front_cap = 0;
    s->len = need;
    s->charlen = ZZ_STR_CHARLEN_UNKNOWN;
    if (need <= ZZ_SSO_MAX) {
        s->cap = 0;   // SSO sentinel
        s->sso[need] = '\0';
    } else {
        size_t cap = need;
        if (cap < 32) cap = 32;
        s->cap = cap;
        ZZ_STAT_INC(heap_buffers);
        s->heap = (char *)malloc(cap + 1);
        if (!s->heap) {
            fprintf(stderr, "zz: out of memory\n");
            exit(1);
        }
        s->heap[need] = '\0';
    }
    return s;
}

// Grow an existing string's buffer to hold at least `new_len` bytes.
// Caller must have already verified new_len > s->cap and refs==1.
// If the string is currently in SSO mode, promotes to heap.
zz_str *str_grow(zz_str *s, size_t new_len) {
    // Small growth that still fits SSO: stay inline, no heap alloc.
    if (new_len <= ZZ_SSO_MAX && s->cap == 0) {
        return s;
    }
    // 2x growth factor (matches Rust `String`): amortized O(1) appends
    // with minimal reallocs on large builds (5k–12k char strings).
    // Total capacity must cover data + front headroom.
    size_t nc = s->cap ? s->cap * 2 : 32;
    size_t need_total = new_len + s->front_cap;
    if (nc < need_total) nc = need_total;
    if (s->cap == 0) {
        // SSO → heap promotion: allocate fresh buffer, copy inline data.
        // Data starts at heap offset 0 (front_cap == 0 for SSO strings).
        ZZ_STAT_INC(heap_buffers);
        char *buf = (char *)malloc(nc + 1);
        if (!buf) {
            fprintf(stderr, "zz: out of memory\n");
            exit(1);
        }
        memcpy(buf, s->sso, s->len);
        buf[s->len] = '\0';
        s->cap = nc;
        s->heap = buf;
    } else {
        // Heap → heap grow: realloc the buffer.
        // Data offset from heap start (front_cap - front) is preserved.
        ZZ_STAT_INC(heap_buffers);
        char *buf = (char *)realloc(s->heap, nc + 1);
        if (!buf) {
            fprintf(stderr, "zz: out of memory\n");
            exit(1);
        }
        s->cap = nc;
        s->heap = buf;
    }
    return s;
}

// Compute and cache the char count of `s`. Scans once; pure-ASCII strings
// end up with charlen == len. Mutable strings are not cached (bytes may
// change), so they always rescan. Called only on a cache miss.
size_t zz_str_char_len_compute(const zz_str *s) {
    if (!s) return 0;
    const unsigned char *p = (const unsigned char *)zz_str_cptr(s);
    size_t n = s->len;
    size_t i = 0;
    const size_t WS = sizeof(size_t);
    const size_t LO = ((size_t)-1) / (size_t)0xFF;
    const size_t HI = LO * (size_t)0x80;
    int ascii = 1;
    while (i < n && (((uintptr_t)(p + i)) & (WS - 1)) != 0) {
        if (p[i] >= 0x80) { ascii = 0; break; }
        i++;
    }
    if (ascii) {
        for (; i + WS <= n; i += WS) {
            size_t w;
            memcpy(&w, p + i, WS);
            if ((w & HI) != 0) { ascii = 0; break; }
        }
    }
    if (ascii) {
        for (; i < n; i++) {
            if (p[i] >= 0x80) { ascii = 0; break; }
        }
    }
    size_t count;
    if (ascii) {
        count = n;
    } else {
        count = 0;
        i = 0;
        while (i < n) {
            i += zz_utf8_seq_len(p + i, n - i);
            count++;
        }
    }
    // Cache on the (heap) object. Cast away const: zz_str values are
    // malloc'd, never truly const, and immutable strings are never mutated
    // in place, so the cached value stays valid for the object's life.
    if (!s->mutable)
        ((zz_str *)s)->charlen = count;
    return count;
}

// Lazily interned 1-char singleton per byte value (0-255). Immortal:
// refs==1 + interned==1, so zz_release skips it. Used by zz_str_get's
// ASCII fast path so `s[i]` allocates nothing.
static zz_str *zz_str_byte_tab[256] = { NULL };

zz_str *zz_str_byte_singleton(unsigned char c) {
    zz_str *s = zz_str_byte_tab[c];
    if (!s) {
        s = str_alloc(1);
        s->interned = 1;
        s->charlen = 1;
        zz_str_ptr(s)[0] = (char)c;
        zz_str_ptr(s)[1] = '\0';
        zz_str_byte_tab[c] = s;
    }
    return s;
}

zz_value zz_str_new(const char *src, size_t len) {
    zz_str *s = str_alloc(len);
    memcpy(zz_str_ptr(s), src, len);
    zz_value v;
    v.tag = ZZ_STR;
    v.s = s;
    return v;
}

// Mutable string: exclusively owned (refs==1, never shared), in-place append.
// cap=0 → SSO for small strings; cap>0 → pre-allocated heap buffer.
zz_value zz_str_new_mut(size_t cap) {
    zz_str *s = zz_str_header_alloc();
    if (!s) {
        fprintf(stderr, "zz: out of memory\n");
        exit(1);
    }
    s->refs = 1;
    s->interned = 0;
    s->mutable = 1;
    s->front = 0;
    s->front_cap = 0;
    s->len = 0;
    s->charlen = ZZ_STR_CHARLEN_UNKNOWN; // mutable strings never cache
    if (cap == 0 || cap <= ZZ_SSO_MAX) {
        s->cap = 0;   // SSO sentinel
        s->sso[0] = '\0';
    } else {
        s->cap = cap;
        ZZ_STAT_INC(heap_buffers);
        s->heap = (char *)malloc(cap + 1);
        if (!s->heap) {
            fprintf(stderr, "zz: out of memory\n");
            exit(1);
        }
        s->heap[0] = '\0';
    }
    zz_value v;
    v.tag = ZZ_MUTABLE_STR;
    v.s = s;
    return v;
}

// In-place append of a zz_str to a mutable string. Never clones — the
// mutable string is always exclusively owned (refs==1, mutable==1).
void zz_str_append_mut_str(zz_value *a, zz_value b) {
    if (a->tag != ZZ_MUTABLE_STR ||
        (b.tag != ZZ_STR && b.tag != ZZ_MUTABLE_STR)) return;
    zz_str *s = a->s;
    size_t la = s->len, lb = b.s->len;
    if (la > SIZE_MAX - lb) {
        fprintf(stderr, "zz error: string concatenation overflow\n");
        exit(1);
    }
    size_t need = la + lb;
    if (s->cap < need) {
        s = str_grow(s, need);
        a->s = s;
    }
    memcpy(zz_str_ptr(s) + la, zz_str_ptr(b.s), lb);
    s->len = need;
    zz_str_ptr(s)[need] = '\0';
}

// In-place append of a C literal to a mutable string.
void zz_str_append_mut_lit(zz_value *a, const char *lit, size_t lit_len) {
    if (a->tag != ZZ_MUTABLE_STR) return;
    zz_str *s = a->s;
    size_t la = s->len;
    size_t need = la + lit_len;
    if (s->cap < need) {
        s = str_grow(s, need);
        a->s = s;
    }
    memcpy(zz_str_ptr(s) + la, lit, lit_len);
    s->len = need;
    zz_str_ptr(s)[need] = '\0';
}

// In-place prepend of a zz_value string to a mutable string.
void zz_str_prepend_mut_str(zz_value *a, zz_value b) {
    if (a->tag != ZZ_MUTABLE_STR || b.tag != ZZ_STR) return;
    zz_str_prepend_mut_lit(a, zz_str_ptr(b.s), b.s->len);
    zz_release(&b);
}

// Freeze a mutable string to an immutable ZZ_STR. If the mutable string
// is exclusively owned (refs==1, mutable==1), flip the tag in place.
// Otherwise (shared — should not happen for well-formed programs), copy.
zz_value zz_str_freeze(zz_value v) {
    if (v.tag == ZZ_STR) return v;   // already immutable
    if (v.tag != ZZ_MUTABLE_STR) return v;
    zz_str *s = v.s;
    if (s->mutable && s->refs == 1) {
        s->mutable = 0;
        v.tag = ZZ_STR;
        return v;
    }
    // Shared mutable string (should not happen): copy to a fresh immutable.
    zz_value out = zz_str_new(zz_str_ptr(s), s->len);
    return out;
}

zz_value zz_str_owned(char *src) {
    size_t len = strlen(src);
    zz_value v = zz_str_new(src, len);
    free(src);
    return v;
}

// ---- small growable byte-buffer builder --------------------------------
// `SB` typedef lives in strings.h (shared with the JSON serializer).
void sb_str(SB *sb, const char *s, size_t n) {
    if (sb->len + n + 1 > sb->cap) {
        size_t nc = sb->cap ? sb->cap * 2 : 256;
        while (nc < sb->len + n + 1) nc *= 2;
        sb->buf = (char *)realloc(sb->buf, nc);
        sb->cap = nc;
    }
    memcpy(sb->buf + sb->len, s, n);
    sb->len += n;
    sb->buf[sb->len] = '\0';
}
char *sb_take(SB *sb) {
    if (!sb->buf) { sb->buf = (char *)malloc(1); sb->buf[0] = '\0'; sb->cap = 1; }
    sb->buf[sb->len] = '\0';
    return sb->buf;
}
// malloc'd NUL-terminated copy of a (possibly embedded-NUL) buffer.
char *copy_cstr(const char *s, size_t n) {
    char *out = (char *)malloc(n + 1);
    if (!out) {
        fprintf(stderr, "zz: out of memory\n");
        exit(1);
    }
    memcpy(out, s, n);
    out[n] = '\0';
    return out;
}

// FFI bridge (see strings.h): string bytes for Rust staticlib callers.
void zz_str_view(zz_value v, const char **out_ptr, size_t *out_len) {
    if (v.tag != ZZ_STR || v.s == NULL) {
        *out_ptr = NULL;
        *out_len = 0;
        return;
    }
    *out_ptr = zz_str_cptr(v.s);
    *out_len = v.s->len;
}


zz_value zz_str_static(const char *src) {
    // Call-site literal cache (P6): the same .rodata address arrives on
    // every loop iteration, so a tiny MRU keyed on POINTER equality
    // (same address ⇒ same bytes) skips strlen + fnv1a + table probe on
    // hits. Misses fall through to the intern table. Thread-local like
    // the header slab; singletons are never freed so entries stay valid.
#define ZZ_LIT_CACHE_N 8
    static __thread const char *zz_lit_keys[ZZ_LIT_CACHE_N];
    static __thread zz_str *zz_lit_vals[ZZ_LIT_CACHE_N];
    static __thread unsigned zz_lit_victim;
    for (unsigned i = 0; i < ZZ_LIT_CACHE_N; i++) {
        if (zz_lit_keys[i] == src) {
            zz_value v;
            v.tag = ZZ_STR;
            v.s = zz_lit_vals[i];
            return v;
        }
    }
    size_t len = strlen(src);
    zz_str *s = intern_lookup_or_create(src, len);
    unsigned vic = zz_lit_victim;
    zz_lit_keys[vic] = src;
    zz_lit_vals[vic] = s;
    zz_lit_victim = (vic + 1) % ZZ_LIT_CACHE_N;
    // Note: do NOT bump refs here — the singleton is permanent and owned
    // by the intern table. Generated code treats the returned zz_value as
    // a borrowed reference; if it ever escapes into zz_assign / zz_release,
    // we must not double-free. Interned objects have refs==1 forever and
    // zz_release checks interned before freeing.
    zz_value v;
    v.tag = ZZ_STR;
    v.s = s;
    return v;
}

// Heal an arena-owned string into an independent heap-owned copy.
// See strings.h for the full contract (retaining stores must heal).
zz_value zz_str_heal_arena(zz_value v) {
    if (v.tag != ZZ_STR || !v.s || v.s->interned || v.s->refs != 0) {
        return v;
    }
    zz_str *s = str_alloc(v.s->len);
    memcpy(zz_str_ptr(s), zz_str_cptr(v.s), v.s->len);
    zz_str_ptr(s)[v.s->len] = '\0';
    zz_value out;
    out.tag = ZZ_STR;
    out.s = s;
    return out;
}

// Arena-aware string constructor. The zz_str header is bump-allocated
// when arena is non-NULL. The data payload still uses malloc (strings
// are often used with slice operations that need stable memory).
zz_value zz_str_new_arena(const char *src, size_t len, zz_arena *arena) {
    zz_str *s;
    if (arena) {
        // Arena-allocated string: header on arena, data handled per size.
        s = (zz_str *)zz_arena_alloc(arena, sizeof(zz_str), 8);
        s->refs = 0;  // sentinel: arena-allocated
        s->interned = 0;
        s->len = len;
        s->charlen = ZZ_STR_CHARLEN_UNKNOWN;
        if (len <= ZZ_SSO_MAX) {
            // Small string: store inline in SSO buffer — zero extra alloc.
            s->cap = 0;
            memcpy(s->sso, src, len);
            s->sso[len] = '\0';
        } else {
            // Large string: allocate data on the arena too.
            s->cap = len;
            s->heap = (char *)zz_arena_alloc(arena, len + 1, 1);
            memcpy(s->heap, src, len);
            s->heap[len] = '\0';
        }
    } else {
        s = str_alloc(len);
        memcpy(zz_str_ptr(s), src, len);
    }
    zz_value v;
    v.tag = ZZ_STR;
    v.s = s;
    return v;
}

// ---- io natives -----------------------------------------------------------

/// Format a double per the canonical rule (IR spec §4): shortest
/// decimal string that round-trips, Rust `Display` semantics, never
/// exponent notation. Produced by the Rust core (`zz_native_rt`
/// `float_fmt`), never formatted in C — this TU must not contain its
/// own float printer. The archive is compiled per link profile:
/// `-DZZ_LINK_FLOAT=1` when the program can hold a float-typed value
/// (`float_link` links the staticlib), `0` otherwise. The 0 variant
/// carries no reference at all: Darwin's ld64 rejects an unresolved
/// `weak_import` in an executable, and a program that can never hold a
/// float must still link without `libzz_native_rt.a`.
/// `ZZ_LINK_FLOAT` is defined by `cache::build_compile_flags`; the
/// default keeps the historical weak-reference shape for direct builds.
#ifndef ZZ_LINK_FLOAT
#define ZZ_LINK_FLOAT 1
#endif

#if ZZ_LINK_FLOAT
#if defined(__APPLE__)
#define ZZ_WEAK_IMPORT_FLOAT __attribute__((weak_import))
#elif defined(ZZ_OS_WINDOWS)
// MSVC/link.exe has no weak symbols: reference the float formatter
// strongly. libzz_native_rt.lib is linked and FLOAT_FMT_SYMBOL is forced
// undefined for every float program (zz_codegen_cc::push_link_inputs),
// so the symbol always resolves — no silent NULL at runtime.
#define ZZ_WEAK_IMPORT_FLOAT 
#else
#define ZZ_WEAK_IMPORT_FLOAT __attribute__((weak))
#endif
size_t zz_float_format_raw(double x, char *buf, size_t cap) ZZ_WEAK_IMPORT_FLOAT;
#endif

// Stack covers every f64 Display rendering (longest observed: 5e-324
// at 326 bytes); the heap spill below is paranoia, never hot.
#define ZZ_FLOAT_STACK 1024

// Render `x` canonically: `*out_len` bytes at the returned pointer
// (`stack`, or malloc'd `*heap` when the core reports more than fits).
// Callers `free(*heap)` (`free(NULL)` is a no-op).
const char *zz_canonical_double(double x, char *stack, char **heap, size_t *out_len) {
#if !ZZ_LINK_FLOAT
    (void)x;
    (void)stack;
    (void)heap;
    (void)out_len;
    fprintf(stderr,
            "zz error: float formatting needs the Rust core "
            "(float-typed program linked without libzz_native_rt; "
            "rebuild without --static)\n");
    exit(1);
#else
#if defined(ZZ_OS_WINDOWS)
    // Strong reference on Windows (no weak symbols): zz_float_format_raw
    // is always provided by libzz_native_rt.lib for float programs, so no
    // null check is needed here (the symbol resolves at link time).
#else
    if (!zz_float_format_raw) {
        fprintf(stderr,
                "zz error: float formatting needs the Rust core "
                "(float-typed program linked without libzz_native_rt; "
                "rebuild without --static)\n");
        exit(1);
    }
#endif
    size_t n = zz_float_format_raw(x, stack, ZZ_FLOAT_STACK);
    if (n < ZZ_FLOAT_STACK) {
        *heap = NULL;
        *out_len = n;
        return stack;
    }
    *heap = (char *)malloc(n + 1);
    if (!*heap) {
        fprintf(stderr, "zz: out of memory (float formatting)\n");
        exit(1);
    }
    *out_len = zz_float_format_raw(x, *heap, n + 1);
    return *heap;
#endif
}

/// Print a double canonically (see above).
static void zz_print_double(FILE *out, double x) {
    char stack[ZZ_FLOAT_STACK];
    char *heap = NULL;
    size_t n = 0;
    const char *s = zz_canonical_double(x, stack, &heap, &n);
    fwrite(s, 1, n, out);
    free(heap);
}

// Maximum nesting for printed values. Values are finite trees, so this is
// only a safety bound against reference cycles built through mutation.
#define ZZ_PRINT_MAX_DEPTH 32
static void zz_print_value_depth(FILE *out, const zz_value *v, int depth);
static void zz_print_value_display_depth(FILE *out, const zz_value *v, int depth);

// User-enum constructor form: qualified name minus the module
// namespace + `(payload, ...)` (`Token.IntLit(5)`, `Token.Eof`),
// matching the VM's Display. `display_inner` selects the Display vs
// Debug recursion for payload values, matching the caller.
static void zz_print_enum_shape(FILE *out, const zz_object *o, int depth, int display_inner) {
    // Namespace strips only when really present (3+ segments), matching
    // the VM: bare `Token.Eof` prints whole, `ns.Token.Eof` shortens.
    const char *t = o->type_name;
    const char *dot = strchr(t, '.');
    const char *shown = (dot && strchr(dot + 1, '.')) ? dot + 1 : t;
    fputs(shown, out);
    fputc('(', out);
    for (size_t i = 0; i < o->len; i++) {
        if (i > 0) fputs(", ", out);
        if (display_inner) {
            zz_print_value_display_depth(out, &o->fields[i * 2 + 1], depth + 1);
        } else {
            zz_print_value_depth(out, &o->fields[i * 2 + 1], depth + 1);
        }
    }
    fputc(')', out);
}

void zz_print_value(FILE *out, const zz_value *v) {
    zz_print_value_depth(out, v, 0);
}

// Display printer: auto-unwraps Option for user-facing output
// (interpolation, println nesting). `.some(v)` renders as `v`,
// `.none` renders as `none` (no dot). Only `zz_dbg` / `:?` keep the
// explicit `.some(...)` / `.none` debug form above.
void zz_print_value_display(FILE *out, const zz_value *v) {
    zz_print_value_display_depth(out, v, 0);
}

static void zz_print_value_depth(FILE *out, const zz_value *v, int depth) {
    switch (v->tag) {
    case ZZ_UNIT:
        break;
    case ZZ_INT:
        fprintf(out, "%lld", (long long)v->i);
        break;
    case ZZ_FLOAT:
        // Canonical rendering comes from the Rust core (spec §4):
        // NaN/inf/-0/integrals all handled there, never in C.
        zz_print_double(out, v->f);
        break;
    case ZZ_BOOL:
        fputs(v->b ? "true" : "false", out);
        break;
    case ZZ_STR:
        fwrite(zz_str_ptr(v->s), 1, v->s->len, out);
        break;
    case ZZ_ARRAY:
        fputs("[", out);
        if (v->arr) {
            for (size_t i = 0; i < v->arr->len; i++) {
                if (i > 0) fputs(", ", out);
                zz_print_value_depth(out, &v->arr->items[i], depth + 1);
            }
        }
        fputs("]", out);
        break;
    case ZZ_BYTES: {
        // Same `[104, 105]` shape as an int array (matches the VM).
        fputs("[", out);
        if (v->bytes && v->bytes->buf) {
            for (size_t i = 0; i < v->bytes->len; i++) {
                if (i > 0) fputs(", ", out);
                fprintf(out, "%u", v->bytes->buf->data[v->bytes->off + i]);
            }
        }
        fputs("]", out);
        break;
    }
    case ZZ_DICT:
        fputs("{", out);
        if (v->dict) {
            for (size_t i = 0; i < v->dict->len; i++) {
                if (i > 0) fputs(", ", out);
                // Keys are values: a string prints raw (no quotes, matching
                // the VM's display), every other type prints its own form.
                zz_print_value_depth(out, &v->dict->entries[i].key, depth + 1);
                fputs(": ", out);
                zz_print_value_depth(out, &v->dict->entries[i].val, depth + 1);
            }
        }
        fputs("}", out);
        break;
    case ZZ_OPTION_SOME:
        fputs(".some(", out);
        if (v->payload) zz_print_value_depth(out, v->payload, depth + 1);
        fputs(")", out);
        break;
    case ZZ_OPTION_NONE:
        fputs(".none", out);
        break;
    case ZZ_RESULT_OK:
        fputs(".ok(", out);
        if (v->payload) zz_print_value_depth(out, v->payload, depth + 1);
        fputs(")", out);
        break;
    case ZZ_RESULT_ERR:
        fputs(".err(", out);
        if (v->payload) zz_print_value_depth(out, v->payload, depth + 1);
        fputs(")", out);
        break;
    case ZZ_RANGE:
        if (v->range && v->range->step != 1) {
            fprintf(out, "%lld..%lld..%lld", (long long)v->range->start,
                    (long long)v->range->end, (long long)v->range->step);
        } else if (v->range) {
            fprintf(out, "%lld..%lld", (long long)v->range->start,
                    (long long)v->range->end);
        } else {
            fputs("0..0", out);
        }
        break;
    case ZZ_FUNC:
        fputs("<func>", out);
        break;
    case ZZ_CHAN:
        fputs("<chan>", out);
        break;
    case ZZ_TASK_JOIN:
        fputs("<task.join>", out);
        break;
    case ZZ_TUPLE:
        fputs("(", out);
        if (v->payload) {
            zz_value *arr = (zz_value *)v->payload;
            if ((*arr).tag == ZZ_ARRAY) {
                for (size_t i = 0; i < (*arr).arr->len; i++) {
                    if (i > 0) fputs(", ", out);
                    zz_print_value_depth(out, &(*arr).arr->items[i], depth + 1);
                }
            }
        }
        fputs(")", out);
        break;
    case ZZ_OBJECT: {
        // Boxed struct: `Type{field: value, ...}`, matching the VM's
        // Display. Embedded fields recurse through the same printer.
        if (!v->obj || depth >= ZZ_PRINT_MAX_DEPTH) {
            fputs("...", out);
            break;
        }
        const zz_object *o = v->obj;
        if (zz_object_is_enum_shape(o)) {
            zz_print_enum_shape(out, o, depth, 0);
            break;
        }
        fputs(zz_object_display_name(o), out);
        fputc('{', out);
        for (size_t i = 0; i < o->len; i++) {
            if (i > 0) fputs(", ", out);
            const zz_value *fname = &o->fields[i * 2];
            if (fname->tag == ZZ_STR && fname->s) {
                fwrite(zz_str_ptr(fname->s), 1, fname->s->len, out);
            } else {
                fputs("?", out);
            }
            fputs(": ", out);
            zz_print_value_depth(out, &o->fields[i * 2 + 1], depth + 1);
        }
        fputc('}', out);
        break;
    }
    case ZZ_TCP_STREAM:
        fputs("<tcp stream>", out);
        break;
    case ZZ_TCP_LISTENER:
        fputs("<tcp listener>", out);
        break;
    case ZZ_FILE:
        fputs("<file>", out);
        break;
    case ZZ_JSON:
        if (v->payload) {
            char *j = json_to_cstr(*v);
            fputs(j, out);
            free(j);
        }
        break;
    case ZZ_FLAT_STR_ARRAY: {
        fputs("[", out);
        if (v->flat_str) {
            zz_flat_str_array *f = v->flat_str;
            for (size_t i = 0; i < f->len; i++) {
                if (i > 0) fputs(", ", out);
                fwrite(f->pairs[i].ptr, 1, f->pairs[i].len, out);
            }
        }
        fputs("]", out);
        break;
    }
    default:
        fputs("<value>", out);
        break;
    }
}

static void zz_print_value_display_depth(FILE *out, const zz_value *v, int depth) {
    // Unwrap consecutive `.some` layers; bare `.none` is `none`.
    while (v->tag == ZZ_OPTION_SOME && v->payload) {
        v = v->payload;
        if (depth >= ZZ_PRINT_MAX_DEPTH) {
            fputs("...", out);
            return;
        }
    }
    if (v->tag == ZZ_OPTION_NONE) {
        fputs("none", out);
        return;
    }
    switch (v->tag) {
    case ZZ_UNIT:
        break;
    case ZZ_INT:
        fprintf(out, "%lld", (long long)v->i);
        break;
    case ZZ_FLOAT:
        // Canonical rendering comes from the Rust core (spec §4):
        // NaN/inf/-0/integrals all handled there, never in C.
        zz_print_double(out, v->f);
        break;
    case ZZ_BOOL:
        fputs(v->b ? "true" : "false", out);
        break;
    case ZZ_STR:
        fwrite(zz_str_ptr(v->s), 1, v->s->len, out);
        break;
    case ZZ_ARRAY:
        fputs("[", out);
        if (v->arr) {
            for (size_t i = 0; i < v->arr->len; i++) {
                if (i > 0) fputs(", ", out);
                zz_print_value_display_depth(out, &v->arr->items[i], depth + 1);
            }
        }
        fputs("]", out);
        break;
    case ZZ_BYTES: {
        fputs("[", out);
        if (v->bytes && v->bytes->buf) {
            for (size_t i = 0; i < v->bytes->len; i++) {
                if (i > 0) fputs(", ", out);
                fprintf(out, "%u", v->bytes->buf->data[v->bytes->off + i]);
            }
        }
        fputs("]", out);
        break;
    }
    case ZZ_DICT:
        fputs("{", out);
        if (v->dict) {
            for (size_t i = 0; i < v->dict->len; i++) {
                if (i > 0) fputs(", ", out);
                zz_print_value_display_depth(out, &v->dict->entries[i].key, depth + 1);
                fputs(": ", out);
                zz_print_value_display_depth(out, &v->dict->entries[i].val, depth + 1);
            }
        }
        fputs("}", out);
        break;
    case ZZ_RESULT_OK:
        fputs(".ok(", out);
        if (v->payload) zz_print_value_display_depth(out, v->payload, depth + 1);
        fputs(")", out);
        break;
    case ZZ_RESULT_ERR:
        fputs(".err(", out);
        if (v->payload) zz_print_value_display_depth(out, v->payload, depth + 1);
        fputs(")", out);
        break;
    case ZZ_RANGE:
        if (v->range && v->range->step != 1) {
            fprintf(out, "%lld..%lld..%lld", (long long)v->range->start,
                    (long long)v->range->end, (long long)v->range->step);
        } else if (v->range) {
            fprintf(out, "%lld..%lld", (long long)v->range->start,
                    (long long)v->range->end);
        } else {
            fputs("0..0", out);
        }
        break;
    case ZZ_FUNC:
        fputs("<func>", out);
        break;
    case ZZ_CHAN:
        fputs("<chan>", out);
        break;
    case ZZ_TASK_JOIN:
        fputs("<task.join>", out);
        break;
    case ZZ_TUPLE:
        fputs("(", out);
        if (v->payload) {
            zz_value *arr = (zz_value *)v->payload;
            if ((*arr).tag == ZZ_ARRAY) {
                for (size_t i = 0; i < (*arr).arr->len; i++) {
                    if (i > 0) fputs(", ", out);
                    zz_print_value_display_depth(out, &(*arr).arr->items[i], depth + 1);
                }
            }
        }
        fputs(")", out);
        break;
    case ZZ_OBJECT: {
        if (!v->obj || depth >= ZZ_PRINT_MAX_DEPTH) {
            fputs("...", out);
            break;
        }
        const zz_object *o = v->obj;
        if (zz_object_is_enum_shape(o)) {
            zz_print_enum_shape(out, o, depth, 1);
            break;
        }
        fputs(zz_object_display_name(o), out);
        fputc('{', out);
        for (size_t i = 0; i < o->len; i++) {
            if (i > 0) fputs(", ", out);
            const zz_value *fname = &o->fields[i * 2];
            if (fname->tag == ZZ_STR && fname->s) {
                fwrite(zz_str_ptr(fname->s), 1, fname->s->len, out);
            } else {
                fputs("?", out);
            }
            fputs(": ", out);
            zz_print_value_display_depth(out, &o->fields[i * 2 + 1], depth + 1);
        }
        fputc('}', out);
        break;
    }
    case ZZ_TCP_STREAM:
        fputs("<tcp stream>", out);
        break;
    case ZZ_TCP_LISTENER:
        fputs("<tcp listener>", out);
        break;
    case ZZ_FILE:
        fputs("<file>", out);
        break;
    case ZZ_JSON:
        if (v->payload) {
            char *j = json_to_cstr(*v);
            fputs(j, out);
            free(j);
        }
        break;
    case ZZ_FLAT_STR_ARRAY: {
        fputs("[", out);
        if (v->flat_str) {
            zz_flat_str_array *f = v->flat_str;
            for (size_t i = 0; i < f->len; i++) {
                if (i > 0) fputs(", ", out);
                fwrite(f->pairs[i].ptr, 1, f->pairs[i].len, out);
            }
        }
        fputs("]", out);
        break;
    }
    default:
        fputs("<value>", out);
        break;
    }
}
// ---- formatting (malloc'd, caller frees) --------------------------------
static char *strdup_len(const char *s, size_t len) {
    char *o = (char *)malloc(len + 1);
    if (!o) {
        fprintf(stderr, "zz: out of memory\n");
        exit(1);
    }
    memcpy(o, s, len);
    o[len] = '\0';
    return o;
}

// Simple growable buffer for value_to_string.
typedef struct {
    char  *buf;
    size_t len;
    size_t cap;
} strbuf;

static void sb_init(strbuf *sb) {
    sb->cap  = 256;
    sb->len  = 0;
    sb->buf = (char *)malloc(sb->cap);
    if (!sb->buf) {
        fprintf(stderr, "zz: out of memory\n");
        exit(1);
    }
    sb->buf[0] = '\0';
}

static void sb_append(strbuf *sb, const char *s, size_t slen) {
    while (sb->len + slen + 1 > sb->cap) {
        sb->cap *= 2;
        sb->buf = (char *)realloc(sb->buf, sb->cap);
        if (!sb->buf) {
            fprintf(stderr, "zz: out of memory\n");
            exit(1);
        }
    }
    memcpy(sb->buf + sb->len, s, slen);
    sb->len += slen;
    sb->buf[sb->len] = '\0';
}

static void sb_append_str(strbuf *sb, const char *s) {
    sb_append(sb, s, strlen(s));
}

static void sb_append_c(strbuf *sb, char c) {
    sb_append(sb, &c, 1);
}

/// Append a double canonically (see `zz_canonical_double`).
static void zz_append_double(strbuf *sb, double x) {
    char stack[ZZ_FLOAT_STACK];
    char *heap = NULL;
    size_t n = 0;
    const char *s = zz_canonical_double(x, stack, &heap, &n);
    sb_append(sb, s, n);
    free(heap);
}

static void zz_value_to_strbuf_depth(strbuf *sb, const zz_value *v, int depth);
static void zz_value_to_display_strbuf_depth(strbuf *sb, const zz_value *v, int depth);

// `strbuf` twin of `zz_print_enum_shape` for `str()` and interpolation.
static void zz_print_enum_shape_sb(
    strbuf *sb,
    const zz_object *o,
    int depth,
    int display_inner
) {
    const char *t = o->type_name;
    const char *dot = strchr(t, '.');
    sb_append_str(sb, (dot && strchr(dot + 1, '.')) ? dot + 1 : t);
    sb_append_c(sb, '(');
    for (size_t i = 0; i < o->len; i++) {
        if (i > 0) sb_append_str(sb, ", ");
        if (display_inner) {
            zz_value_to_display_strbuf_depth(sb, &o->fields[i * 2 + 1], depth + 1);
        } else {
            zz_value_to_strbuf_depth(sb, &o->fields[i * 2 + 1], depth + 1);
        }
    }
    sb_append_c(sb, ')');
}

static void zz_value_to_strbuf(strbuf *sb, const zz_value *v) {
    zz_value_to_strbuf_depth(sb, v, 0);
}

static void zz_value_to_strbuf_depth(strbuf *sb, const zz_value *v, int depth) {
    char buf[128];
    switch (v->tag) {
    case ZZ_UNIT:
        break;
    case ZZ_INT:
        snprintf(buf, sizeof buf, "%lld", (long long)v->i);
        sb_append_str(sb, buf);
        break;
    case ZZ_FLOAT:
        // Canonical rendering comes from the Rust core (spec §4).
        zz_append_double(sb, v->f);
        break;
    case ZZ_BOOL:
        sb_append_str(sb, v->b ? "true" : "false");
        break;
    case ZZ_STR:
    case ZZ_MUTABLE_STR:
        sb_append(sb, zz_str_ptr(v->s), v->s->len);
        break;
    case ZZ_ARRAY:
        sb_append_c(sb, '[');
        if (v->arr) {
            for (size_t i = 0; i < v->arr->len; i++) {
                if (i > 0) sb_append_str(sb, ", ");
                zz_value_to_strbuf_depth(sb, &v->arr->items[i], depth + 1);
            }
        }
        sb_append_c(sb, ']');
        break;
    case ZZ_BYTES: {
        sb_append_c(sb, '[');
        if (v->bytes && v->bytes->buf) {
            for (size_t i = 0; i < v->bytes->len; i++) {
                if (i > 0) sb_append_str(sb, ", ");
                char num[4];
                snprintf(num, sizeof num, "%u",
                         v->bytes->buf->data[v->bytes->off + i]);
                sb_append_str(sb, num);
            }
        }
        sb_append_c(sb, ']');
        break;
    }
    case ZZ_DICT:
        sb_append_c(sb, '{');
        if (v->dict) {
            for (size_t i = 0; i < v->dict->len; i++) {
                if (i > 0) sb_append_str(sb, ", ");
                zz_value_to_strbuf_depth(sb, &v->dict->entries[i].key, depth + 1);
                sb_append_str(sb, ": ");
                zz_value_to_strbuf_depth(sb, &v->dict->entries[i].val, depth + 1);
            }
        }
        sb_append_c(sb, '}');
        break;
    case ZZ_OPTION_SOME:
        sb_append_str(sb, ".some(");
        if (v->payload) zz_value_to_strbuf_depth(sb, v->payload, depth + 1);
        sb_append_c(sb, ')');
        break;
    case ZZ_OPTION_NONE:
        sb_append_str(sb, ".none");
        break;
    case ZZ_RESULT_OK:
        sb_append_str(sb, ".ok(");
        if (v->payload) zz_value_to_strbuf_depth(sb, v->payload, depth + 1);
        sb_append_c(sb, ')');
        break;
    case ZZ_RESULT_ERR:
        sb_append_str(sb, ".err(");
        if (v->payload) zz_value_to_strbuf_depth(sb, v->payload, depth + 1);
        sb_append_c(sb, ')');
        break;
    case ZZ_RANGE:
        if (v->range && v->range->step != 1) {
            snprintf(buf, sizeof buf, "%lld..%lld..%lld", (long long)v->range->start,
                     (long long)v->range->end, (long long)v->range->step);
        } else if (v->range) {
            snprintf(buf, sizeof buf, "%lld..%lld", (long long)v->range->start,
                     (long long)v->range->end);
        } else {
            snprintf(buf, sizeof buf, "0..0");
        }
        sb_append_str(sb, buf);
        break;
    case ZZ_FUNC:
        sb_append_str(sb, "<func>");
        break;
    case ZZ_CHAN:
        sb_append_str(sb, "<chan>");
        break;
    case ZZ_TASK_JOIN:
        sb_append_str(sb, "<task.join>");
        break;
    case ZZ_TUPLE:
        sb_append_str(sb, "(");
        if (v->payload) {
            zz_value *arr = (zz_value *)v->payload;
            if ((*arr).tag == ZZ_ARRAY) {
                for (size_t i = 0; i < (*arr).arr->len; i++) {
                    if (i > 0) sb_append_str(sb, ", ");
                    zz_value_to_strbuf_depth(sb, &(*arr).arr->items[i], depth + 1);
                }
            }
        }
        sb_append_str(sb, ")");
        break;
    case ZZ_OBJECT: {
        // Boxed struct: `Type{field: value, ...}`, matching the VM's
        // Display. Embedded fields recurse through the same printer.
        if (!v->obj || depth >= ZZ_PRINT_MAX_DEPTH) {
            sb_append_str(sb, "...");
            break;
        }
        const zz_object *o = v->obj;
        if (zz_object_is_enum_shape(o)) {
            zz_print_enum_shape_sb(sb, o, depth, 0);
            break;
        }
        sb_append_str(sb, zz_object_display_name(o));
        sb_append_c(sb, '{');
        for (size_t i = 0; i < o->len; i++) {
            if (i > 0) sb_append_str(sb, ", ");
            const zz_value *fname = &o->fields[i * 2];
            if (fname->tag == ZZ_STR && fname->s) {
                sb_append(sb, zz_str_ptr(fname->s), fname->s->len);
            } else {
                sb_append_c(sb, '?');
            }
            sb_append_str(sb, ": ");
            zz_value_to_strbuf_depth(sb, &o->fields[i * 2 + 1], depth + 1);
        }
        sb_append_c(sb, '}');
        break;
    }
    case ZZ_TCP_STREAM:
        sb_append_str(sb, "<tcp stream>");
        break;
    case ZZ_TCP_LISTENER:
        sb_append_str(sb, "<tcp listener>");
        break;
    case ZZ_FILE:
        sb_append_str(sb, "<file>");
        break;
    case ZZ_JSON:
        if (v->payload) {
            char *j = json_to_cstr(*v);
            sb_append_str(sb, j);
            free(j);
        }
        break;
    default:
        sb_append_str(sb, "<value>");
        break;
    }
}

char *zz_value_to_string(const zz_value *v) {
    strbuf sb;
    sb_init(&sb);
    zz_value_to_strbuf(&sb, v);
    return sb.buf;
}

// Display variant: auto-unwraps Option (`.some(v)` → `v`, `.none` →
// `none`) recursively, so interpolation / `str()` / `println` nesting
// never leak the raw variant structure. Only `zz_dbg` / `:?` keep it.
static void zz_value_to_display_strbuf_depth(strbuf *sb, const zz_value *v, int depth);

static void zz_value_to_display_strbuf(strbuf *sb, const zz_value *v) {
    zz_value_to_display_strbuf_depth(sb, v, 0);
}

static void zz_value_to_display_strbuf_depth(strbuf *sb, const zz_value *v, int depth) {
    if (depth >= ZZ_PRINT_MAX_DEPTH) {
        sb_append_str(sb, "...");
        return;
    }
    // Unwrap consecutive `.some` layers; bare `.none` is `none`.
    while (v->tag == ZZ_OPTION_SOME && v->payload) {
        v = v->payload;
    }
    if (v->tag == ZZ_OPTION_NONE) {
        sb_append_str(sb, "none");
        return;
    }
    char buf[128];
    switch (v->tag) {
    case ZZ_UNIT:
        break;
    case ZZ_INT:
        snprintf(buf, sizeof buf, "%lld", (long long)v->i);
        sb_append_str(sb, buf);
        break;
    case ZZ_FLOAT:
        // Canonical rendering comes from the Rust core (spec §4).
        zz_append_double(sb, v->f);
        break;
    case ZZ_BOOL:
        sb_append_str(sb, v->b ? "true" : "false");
        break;
    case ZZ_STR:
    case ZZ_MUTABLE_STR:
        sb_append(sb, zz_str_ptr(v->s), v->s->len);
        break;
    case ZZ_ARRAY:
        sb_append_c(sb, '[');
        if (v->arr) {
            for (size_t i = 0; i < v->arr->len; i++) {
                if (i > 0) sb_append_str(sb, ", ");
                zz_value_to_display_strbuf_depth(sb, &v->arr->items[i], depth + 1);
            }
        }
        sb_append_c(sb, ']');
        break;
    case ZZ_BYTES: {
        sb_append_c(sb, '[');
        if (v->bytes && v->bytes->buf) {
            for (size_t i = 0; i < v->bytes->len; i++) {
                if (i > 0) sb_append_str(sb, ", ");
                char num[4];
                snprintf(num, sizeof num, "%u",
                         v->bytes->buf->data[v->bytes->off + i]);
                sb_append_str(sb, num);
            }
        }
        sb_append_c(sb, ']');
        break;
    }
    case ZZ_DICT:
        sb_append_c(sb, '{');
        if (v->dict) {
            for (size_t i = 0; i < v->dict->len; i++) {
                if (i > 0) sb_append_str(sb, ", ");
                zz_value_to_display_strbuf_depth(sb, &v->dict->entries[i].key, depth + 1);
                sb_append_str(sb, ": ");
                zz_value_to_display_strbuf_depth(sb, &v->dict->entries[i].val, depth + 1);
            }
        }
        sb_append_c(sb, '}');
        break;
    case ZZ_RESULT_OK:
        sb_append_str(sb, ".ok(");
        if (v->payload) zz_value_to_display_strbuf_depth(sb, v->payload, depth + 1);
        sb_append_c(sb, ')');
        break;
    case ZZ_RESULT_ERR:
        sb_append_str(sb, ".err(");
        if (v->payload) zz_value_to_display_strbuf_depth(sb, v->payload, depth + 1);
        sb_append_c(sb, ')');
        break;
    case ZZ_RANGE:
        if (v->range && v->range->step != 1) {
            snprintf(buf, sizeof buf, "%lld..%lld..%lld", (long long)v->range->start,
                     (long long)v->range->end, (long long)v->range->step);
        } else if (v->range) {
            snprintf(buf, sizeof buf, "%lld..%lld", (long long)v->range->start,
                     (long long)v->range->end);
        } else {
            snprintf(buf, sizeof buf, "0..0");
        }
        sb_append_str(sb, buf);
        break;
    case ZZ_FUNC:
        sb_append_str(sb, "<func>");
        break;
    case ZZ_CHAN:
        sb_append_str(sb, "<chan>");
        break;
    case ZZ_TASK_JOIN:
        sb_append_str(sb, "<task.join>");
        break;
    case ZZ_FLAT_STR_ARRAY: {
        sb_append_str(sb, "[");
        if (v->flat_str) {
            zz_flat_str_array *f = v->flat_str;
            for (size_t i = 0; i < f->len; i++) {
                if (i > 0) sb_append_str(sb, ", ");
                sb_append(sb, f->pairs[i].ptr, f->pairs[i].len);
            }
        }
        sb_append_str(sb, "]");
        break;
    }
    case ZZ_TUPLE:
        sb_append_str(sb, "(");
        if (v->payload) {
            zz_value *arr = (zz_value *)v->payload;
            if ((*arr).tag == ZZ_ARRAY) {
                for (size_t i = 0; i < (*arr).arr->len; i++) {
                    if (i > 0) sb_append_str(sb, ", ");
                    zz_value_to_display_strbuf_depth(sb, &(*arr).arr->items[i], depth + 1);
                }
            }
        }
        sb_append_str(sb, ")");
        break;
    case ZZ_OBJECT: {
        if (!v->obj || depth >= ZZ_PRINT_MAX_DEPTH) {
            sb_append_str(sb, "...");
            break;
        }
        const zz_object *o = v->obj;
        if (zz_object_is_enum_shape(o)) {
            zz_print_enum_shape_sb(sb, o, depth, 1);
            break;
        }
        sb_append_str(sb, zz_object_display_name(o));
        sb_append_c(sb, '{');
        for (size_t i = 0; i < o->len; i++) {
            if (i > 0) sb_append_str(sb, ", ");
            const zz_value *fname = &o->fields[i * 2];
            if (fname->tag == ZZ_STR && fname->s) {
                sb_append(sb, zz_str_ptr(fname->s), fname->s->len);
            } else {
                sb_append_c(sb, '?');
            }
            sb_append_str(sb, ": ");
            zz_value_to_display_strbuf_depth(sb, &o->fields[i * 2 + 1], depth + 1);
        }
        sb_append_c(sb, '}');
        break;
    }
    case ZZ_TCP_STREAM:
        sb_append_str(sb, "<tcp stream>");
        break;
    case ZZ_TCP_LISTENER:
        sb_append_str(sb, "<tcp listener>");
        break;
    case ZZ_FILE:
        sb_append_str(sb, "<file>");
        break;
    case ZZ_JSON:
        if (v->payload) {
            char *j = json_to_cstr(*v);
            sb_append_str(sb, j);
            free(j);
        }
        break;
    default:
        sb_append_str(sb, "<value>");
        break;
    }
}

char *zz_value_to_display_string(const zz_value *v) {
    strbuf sb;
    sb_init(&sb);
    zz_value_to_display_strbuf(&sb, v);
    return sb.buf;
}

// zz_to_str_fmt(val, spec) — format a value using a format spec string.
// The spec is the part after `:` in f-strings, e.g. ".2f", "x", "X", "o", "b".
// Display semantics: Option auto-unwraps (`.some(v)` → `v`, `.none` →
// `none`); explicit `?` / `debug` specs preserve the debug form.
// If spec is NULL or empty, falls back to display string.
char *zz_to_str_fmt(zz_value v, const char *spec) {
    if (!spec || spec[0] == '\0') return zz_value_to_display_string(&v);
    // Explicit debug formatting preserves wrappers.
    if (strcmp(spec, "?") == 0 || strcmp(spec, "debug") == 0) {
        return zz_value_to_string(&v);
    }
    // Auto-unwrap Option layers for display before applying the spec.
    while (v.tag == ZZ_OPTION_SOME && v.payload) {
        v = *v.payload;
    }
    if (v.tag == ZZ_OPTION_NONE) {
        return strdup_len("none", 4);
    }
    // Float format: .Nf, .Ne, .Ng, etc. Only applies when the spec starts
    // with '.' (integer specs like x/X/o/b/d on a float fall through to
    // display string, matching the VM).
    if (v.tag == ZZ_FLOAT && spec[0] == '.') {
        double d = v.f;
        char fmt[32];
        snprintf(fmt, sizeof fmt, "%%%s", spec);
        char buf[256];
        snprintf(buf, sizeof buf, fmt, d);
        return strdup_len(buf, strlen(buf));
    }
    // Integer format: x, X, o, b, d
    if (v.tag == ZZ_INT) {
        int64_t i = v.i;
        char buf[128];
        if (strcmp(spec, "x") == 0) { snprintf(buf, sizeof buf, "%llx", (unsigned long long)i); }
        else if (strcmp(spec, "X") == 0) { snprintf(buf, sizeof buf, "%llX", (unsigned long long)i); }
        else if (strcmp(spec, "o") == 0) { snprintf(buf, sizeof buf, "%llo", (unsigned long long)i); }
        else if (strcmp(spec, "b") == 0) {
            // Binary
            if (i == 0) { buf[0] = '0'; buf[1] = '\0'; }
            else {
                int pos = 0;
                unsigned long long u = (unsigned long long)i;
                char tmp[64];
                while (u > 0) { tmp[pos++] = '0' + (u & 1); u >>= 1; }
                for (int j = 0; j < pos; j++) buf[j] = tmp[pos - 1 - j];
                buf[pos] = '\0';
            }
        }
        else if (strcmp(spec, "d") == 0) { snprintf(buf, sizeof buf, "%lld", (long long)i); }
        else { snprintf(buf, sizeof buf, "%lld", (long long)i); }
        return strdup_len(buf, strlen(buf));
    }
    // Float with .Nf etc. when value is int
    if (v.tag == ZZ_INT && spec[0] == '.') {
        double d = (double)v.i;
        char fmt[32];
        snprintf(fmt, sizeof fmt, "%%%s", spec);
        char buf[256];
        snprintf(buf, sizeof buf, fmt, d);
        return strdup_len(buf, strlen(buf));
    }
    return zz_value_to_display_string(&v);
}
zz_value zz_binop_cat(zz_value a, zz_value b) {
    // Mutable string + anything: in-place append, consume b.
    if (a.tag == ZZ_MUTABLE_STR && b.tag == ZZ_STR) {
        zz_str_append_mut_str(&a, b);
        zz_release(&b);
        return a;
    }
    if (a.tag == ZZ_STR && b.tag == ZZ_STR) {
        size_t la = a.s->len, lb = b.s->len;
        if (la > SIZE_MAX - lb) {
            fprintf(stderr, "zz error: string concatenation overflow\n");
            exit(1);
        }
        size_t need = la + lb;
        zz_str *out;
        // Aliasing (a.s == b.s, e.g. `s = s + s`) means both operands are
        // the same allocation. The in-place path would memcpy overlapping
        // memory (UB), and the copy path would free the shared buffer
        // twice if both releases run. Detect it up front: read from `a`
        // for both halves and release `a` exactly once.
        bool aliased = (a.s == b.s);
        // In-place fast path: a is uniquely owned (refs==1) and is NOT
        // interned (we must never mutate an interned singleton) and has
        // capacity for the result. SSO strings (cap==0) are reusable when
        // the result still fits inline. Only valid for distinct operands.
        // Consume semantics: the caller transfers ownership of both inputs.
        // Generated code only ever passes owned temporaries (zz_clone bumps,
        // call results, literals) that are never read again, so releasing
        // what we don't reuse keeps `s = s + x` chains leak-free. Releases
        // are no-ops for interned singletons and arena strings (refs==0).
        if (!aliased && a.s->refs == 1 && !a.s->interned
            && (a.s->cap >= need || (a.s->cap == 0 && need <= ZZ_SSO_MAX))) {
            out = a.s;
            memcpy(zz_str_ptr(out) + la, zz_str_ptr(b.s), lb);
            out->len = need;
            out->charlen = ZZ_STR_CHARLEN_UNKNOWN; // bytes changed in place
            zz_str_ptr(out)[need] = '\0';
            zz_release(&b);
            zz_value v;
            v.tag = ZZ_STR;
            v.s = out;
            return v;
        }
        out = str_alloc(need);
        memcpy(zz_str_ptr(out), zz_str_ptr(a.s), la);
        if (aliased) {
            memcpy(zz_str_ptr(out) + la, zz_str_ptr(a.s), lb);
        } else {
            memcpy(zz_str_ptr(out) + la, zz_str_ptr(b.s), lb);
        }
        zz_release(&a);
        if (!aliased) zz_release(&b);
        zz_value v;
        v.tag = ZZ_STR;
        v.s = out;
        return v;
    }
    return zz_binop(ZZOP_ADD, a, b);
}

// Arena-aware string concatenation. Allocates the result zz_str on the
// given arena (refs=0 sentinel), so zz_release skips it and the bulk
// arena reset reclaims everything at scope exit. Zero heap malloc for
// the string header+data.
// Consume semantics (mirrors zz_binop_cat): both inputs are owned
// temporaries and are released when heap-owned. Arena/interned inputs
// are no-ops under zz_release, so chains like
// cat_arena(cat_arena(clone(s), lit), call) stay leak-free.
zz_value zz_binop_cat_arena(zz_value a, zz_value b, zz_arena *arena) {
    if (a.tag == ZZ_STR && b.tag == ZZ_STR && arena) {
        size_t la = a.s->len, lb = b.s->len;
        if (la > SIZE_MAX - lb) {
            fprintf(stderr, "zz error: string concatenation overflow\n");
            exit(1);
        }
        size_t need = la + lb;
        // Copy the payload bytes first: `a` may live in this same arena
        // block, and the header alloc below can overflow-adopt that block.
        // Reading la/lb bytes off the adopted (but still mapped) chunk
        // stays valid, but copying up front keeps the logic independent
        // of the allocator's growth strategy.
        const char *pa = zz_str_cptr(a.s);
        const char *pb = zz_str_cptr(b.s);
        zz_str *out = (zz_str *)zz_arena_alloc(arena, sizeof(zz_str), 8);
        out->refs = 0;      // arena sentinel
        out->interned = 0;
        out->len = need;
        out->charlen = ZZ_STR_CHARLEN_UNKNOWN; // not yet scanned; len() must rescan
        if (need <= ZZ_SSO_MAX) {
            out->cap = 0;
            memcpy(out->sso, pa, la);
            memcpy(out->sso + la, pb, lb);
            out->sso[need] = '\0';
        } else {
            out->cap = need;
            out->heap = (char *)zz_arena_alloc(arena, need + 1, 1);
            memcpy(out->heap, pa, la);
            memcpy(out->heap + la, pb, lb);
            out->heap[need] = '\0';
        }
        zz_release(&a);
        zz_release(&b);
        zz_value v;
        v.tag = ZZ_STR;
        v.s = out;
        return v;
    }
    // Fallback: non-string or no arena — use heap path
    return zz_binop_cat(a, b);
}

// Three-operand string concatenation on the arena: a + b + c in a single
// allocation. Eliminates the intermediate arena string + extra memcpy that
// nested `zz_binop_cat_arena` calls pay for patterns like
// `"item_" + str(i) + "_data"`. Returns `zz_unit()` on type mismatch.
zz_value zz_str_cat3_arena(zz_value a, zz_value b, zz_value c, zz_arena *arena) {
    if (a.tag != ZZ_STR || b.tag != ZZ_STR || c.tag != ZZ_STR || !arena) {
        return zz_unit();
    }
    size_t la = a.s->len, lb = b.s->len, lc = c.s->len;
    if (la > SIZE_MAX - lb || (size_t)(la + lb) > SIZE_MAX - lc) {
        fprintf(stderr, "zz error: string concatenation overflow\n");
        exit(1);
    }
    size_t need = la + lb + lc;
    const char *pa = zz_str_cptr(a.s);
    const char *pb = zz_str_cptr(b.s);
    const char *pc = zz_str_cptr(c.s);
    zz_str *out = (zz_str *)zz_arena_alloc(arena, sizeof(zz_str), 8);
    out->refs = 0;
    out->interned = 0;
    out->len = need;
    out->charlen = ZZ_STR_CHARLEN_UNKNOWN; // not yet scanned
    if (need <= ZZ_SSO_MAX) {
        out->cap = 0;
        memcpy(out->sso, pa, la);
        memcpy(out->sso + la, pb, lb);
        memcpy(out->sso + la + lb, pc, lc);
        out->sso[need] = '\0';
    } else {
        out->cap = need;
        out->heap = (char *)zz_arena_alloc(arena, need + 1, 1);
        memcpy(out->heap, pa, la);
        memcpy(out->heap + la, pb, lb);
        memcpy(out->heap + la + lb, pc, lc);
        out->heap[need] = '\0';
    }
    zz_release(&a);
    zz_release(&b);
    zz_release(&c);
    zz_value v;
    v.tag = ZZ_STR;
    v.s = out;
    return v;
}


zz_value zz_binop_cat_str(zz_value a, zz_value b) {
    char *sv = zz_value_to_display_string(&b);
    zz_value sb = zz_str_owned(sv);
    // zz_binop_cat consumes both inputs, so `sb` ownership transfers —
    // no extra release here (it would double-free sb's heap buffer).
    return zz_binop_cat(a, sb);
}

// In-place append used by loop lowerings (`s = s + literal`). Mutates *a
// in place. If *a is not a string or its buffer can't be reused, fall back
// to zz_binop_cat + zz_assign semantics via the caller.
void zz_str_append_str(zz_value *a, zz_value b) {
    if (a->tag != ZZ_STR && a->tag != ZZ_MUTABLE_STR) return;
    if (b.tag != ZZ_STR) return;
    size_t la = a->s->len, lb = b.s->len;
    size_t need = la + lb;
    // Mutable strings are always exclusively owned: in-place append, no clone.
    if (a->s->mutable || (a->s->refs == 1 && !a->s->interned)) {
        if (a->s->cap < need) {
            a->s = str_grow(a->s, need);
        }
        a->s->charlen = ZZ_STR_CHARLEN_UNKNOWN; // bytes changed in place
        memcpy(zz_str_ptr(a->s) + la, zz_str_ptr(b.s), lb);
        a->s->len = need;
        zz_str_ptr(a->s)[need] = '\0';
        return;
    }
    // Buffer not reusable: replace with a fresh allocation. Release the
    // old ref first so we don't leak (and don't double-free if the old
    // buffer happened to be interned — refs==1 interned strings stay put).
    // Arena-owned source (refs==0 sentinel) is abandoned, never released
    // or mutated: the arena reclaims it at reset.
    zz_str *fresh = str_alloc(need);
    memcpy(zz_str_ptr(fresh), zz_str_ptr(a->s), la);
    memcpy(zz_str_ptr(fresh) + la, zz_str_ptr(b.s), lb);
    // B13: mirror zz_release_arc — mutable strings are exclusively owned,
    // free directly without atomics; shared immutable strings use the
    // atomic last-owner path; arena (refs==0) and interned strings are
    // skipped. (Mutable strings take the in-place early-return above, so
    // the mutable arm is defensive consistency for any future path.)
    if (a->s->mutable) {
        if (a->s->cap > 0) free(a->s->heap);
        zz_str_header_free(a->s);
    } else if (!a->s->interned && a->s->refs != 0
        && __atomic_sub_fetch(&a->s->refs, 1, __ATOMIC_ACQ_REL) == 0) {
        if (a->s->cap > 0) free(a->s->heap);
        zz_str_header_free(a->s);
    }
    a->s = fresh;
}

// Variant: prepend `lit` (raw C string) into `*a` in place when `a` is
// uniquely owned (refs==1) and not interned.
// Fast path: when front headroom is available (front_cap > front), prepends
// into reserved front space in O(1) with NO memmove — just a memcpy of the
// literal and a cursor decrement. This makes hot `s = "lit" + s` loops
// O(n) total instead of O(n²).
// When front headroom is exhausted, rebalances: memmoves content to center
// of buffer and reserves fresh front headroom (amortized O(1)).
// Falls back to a fresh allocation (clone) when `a` is shared or interned.
// `lit` is read only, never mutated.
// Generated for hot `s = "lit" + s` loops.
void zz_str_prepend_mut_lit(zz_value *a, const char *lit, size_t lit_len) {
    if (a->tag != ZZ_STR && a->tag != ZZ_MUTABLE_STR) return;
    zz_str *s = a->s;
    size_t llen = lit_len;
    size_t la = s->len;
    size_t need = la + llen;
    // Mutable strings are always exclusively owned: in-place prepend, no clone.
    if (s->mutable || (s->refs == 1 && !s->interned)) {
        // Fast path: prepend into front headroom (O(1), no memmove).
        if (s->front + llen <= s->front_cap) {
            if (s->cap < need) {
                s = str_grow(s, need);
                a->s = s;
                s = a->s;
            }
            char *ptr = zz_str_ptr(s) - llen;
            memcpy(ptr, lit, llen);
            s->front += llen;
            s->len = need;
            s->charlen = ZZ_STR_CHARLEN_UNKNOWN; // bytes changed in place
            zz_str_ptr(s)[need] = '\0';
            return;
        }
        // Front headroom exhausted or none allocated: reserve front headroom
        // and rebalance content to center of buffer.
        size_t front_headroom = s->front_cap > 0 ? s->front_cap : (need / 4 + 32);
        size_t need_total = need + front_headroom;
        if (s->cap < need_total) {
            s = str_grow(s, need_total);
            a->s = s;
            s = a->s;
        }
        // Move existing content to start after front headroom.
        char *old_data = zz_str_ptr(s);
        char *new_data = s->heap + front_headroom;
        if (la > 0 && old_data != new_data) {
            memmove(new_data, old_data, la);
        }
        // Write lit at the start of front headroom.
        memcpy(new_data - llen, lit, llen);
        s->front_cap = front_headroom;
        s->front = llen;
        s->len = need;
        s->charlen = ZZ_STR_CHARLEN_UNKNOWN; // bytes changed in place
        zz_str_ptr(s)[need] = '\0';
        return;
    }
    // Buffer not reusable: fresh allocation with lit first, then old content.
    zz_str *fresh = str_alloc(need);
    memcpy(zz_str_ptr(fresh), lit, llen);
    memcpy(zz_str_ptr(fresh) + llen, zz_str_ptr(a->s), la);
    if (a->s->mutable) {
        if (a->s->cap > 0) free(a->s->heap);
        zz_str_header_free(a->s);
    } else if (!a->s->interned && a->s->refs != 0
        && __atomic_sub_fetch(&a->s->refs, 1, __ATOMIC_ACQ_REL) == 0) {
        if (a->s->cap > 0) free(a->s->heap);
        zz_str_header_free(a->s);
    }
    a->s = fresh;
}

// Variant: append a C literal directly without allocating a temporary
// zz_str. Used by the most common hot pattern `s = s + "x"`.
void zz_str_append_lit(zz_value *a, const char *lit, size_t lit_len) {
    if (a->tag != ZZ_STR && a->tag != ZZ_MUTABLE_STR) return;
    size_t la = a->s->len;
    size_t need = la + lit_len;
    // Mutable strings are always exclusively owned: in-place append, no clone.
    if (a->s->mutable || (a->s->refs == 1 && !a->s->interned)) {
        if (a->s->cap < need) {
            a->s = str_grow(a->s, need);
        }
        a->s->charlen = ZZ_STR_CHARLEN_UNKNOWN; // bytes changed in place
        memcpy(zz_str_ptr(a->s) + la, lit, lit_len);
        a->s->len = need;
        zz_str_ptr(a->s)[need] = '\0';
        return;
    }
    zz_str *fresh = str_alloc(need);
    memcpy(zz_str_ptr(fresh), zz_str_ptr(a->s), la);
    memcpy(zz_str_ptr(fresh) + la, lit, lit_len);
    // B13: mirror zz_release_arc — mutable strings are exclusively owned,
    // free directly without atomics; shared immutable strings use the
    // atomic last-owner path; arena (refs==0) and interned strings are
    // skipped. (Mutable strings take the in-place early-return above, so
    // the mutable arm is defensive consistency for any future path.)
    if (a->s->mutable) {
        if (a->s->cap > 0) free(a->s->heap);
        zz_str_header_free(a->s);
    } else if (!a->s->interned && a->s->refs != 0
        && __atomic_sub_fetch(&a->s->refs, 1, __ATOMIC_ACQ_REL) == 0) {
        if (a->s->cap > 0) free(a->s->heap);
        zz_str_header_free(a->s);
    }
    a->s = fresh;
}
// str.length(s) — string length in chars (Unicode scalar values),
// matching the VM (`s.chars().count()`). Byte length stays in `s->len`
// for storage; only this user-visible measure counts chars.
zz_value zz_str_length(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR && s.tag != ZZ_MUTABLE_STR) return (zz_value){ZZ_INT, {.i = 0}};
    return (zz_value){ZZ_INT, {.i = (int64_t)zz_str_char_len(s.s)}};
}

// --- Unicode case folding helpers (matching VM's Rust to_lowercase/to_uppercase) ---

// Decode one UTF-8 sequence from `p` (with `remain` bytes available).
// Returns the Unicode scalar value and sets *seq_len to the byte length.
// Invalid bytes resolve to the raw byte value (never crashes).
static inline uint32_t zz_utf8_decode(const unsigned char *p, size_t remain, size_t *seq_len) {
    size_t l = zz_utf8_seq_len(p, remain);
    *seq_len = l;
    if (l == 1) return p[0];
    if (l == 2) {
        return ((uint32_t)(p[0] & 0x1F) << 6) | (uint32_t)(p[1] & 0x3F);
    }
    if (l == 3) {
        return ((uint32_t)(p[0] & 0x0F) << 12) |
               ((uint32_t)(p[1] & 0x3F) << 6) |
               (uint32_t)(p[2] & 0x3F);
    }
    // l == 4
    return ((uint32_t)(p[0] & 0x07) << 18) |
           ((uint32_t)(p[1] & 0x3F) << 12) |
           ((uint32_t)(p[2] & 0x3F) << 6) |
           (uint32_t)(p[3] & 0x3F);
}

// Encode Unicode scalar value `v` as UTF-8 into `buf`. Returns bytes written.
static inline size_t zz_utf8_encode(uint32_t v, char *buf) {
    if (v < 0x80) {
        buf[0] = (char)v;
        return 1;
    }
    if (v < 0x800) {
        buf[0] = (char)(0xC0 | (v >> 6));
        buf[1] = (char)(0x80 | (v & 0x3F));
        return 2;
    }
    if (v < 0x10000) {
        buf[0] = (char)(0xE0 | (v >> 12));
        buf[1] = (char)(0x80 | ((v >> 6) & 0x3F));
        buf[2] = (char)(0x80 | (v & 0x3F));
        return 3;
    }
    buf[0] = (char)(0xF0 | (v >> 18));
    buf[1] = (char)(0x80 | ((v >> 12) & 0x3F));
    buf[2] = (char)(0x80 | ((v >> 6) & 0x3F));
    buf[3] = (char)(0x80 | (v & 0x3F));
    return 4;
}

// Case-folding entry: maps a Unicode code point to its lowercase and
// uppercase equivalents. `lower_len`/`upper_len` are UTF-8 byte lengths
// of the mapped result (1..3 bytes; most mappings are 1:1).
struct case_fold {
    uint32_t cp;
    uint32_t lower;
    uint8_t lower_len;
    uint32_t upper;
    uint8_t upper_len;
};

// Latin-1 Supplement case pairs (U+00C0-U+00FF). Mostly ±0x20, with
// exceptions handled individually below. Index = cp - 0xC0.
static const struct case_fold latin1_supplement[32] = {
    {0x00C0, 0x00E0, 2, 0x00C0, 2}, {0x00C1, 0x00E1, 2, 0x00C1, 2},
    {0x00C2, 0x00E2, 2, 0x00C2, 2}, {0x00C3, 0x00E3, 2, 0x00C3, 2},
    {0x00C4, 0x00E4, 2, 0x00C4, 2}, {0x00C5, 0x00E5, 2, 0x00C5, 2},
    {0x00C6, 0x00E6, 2, 0x00C6, 2}, {0x00C7, 0x00E7, 2, 0x00C7, 2},
    {0x00C8, 0x00E8, 2, 0x00C8, 2}, {0x00C9, 0x00E9, 2, 0x00C9, 2},
    {0x00CA, 0x00EA, 2, 0x00CA, 2}, {0x00CB, 0x00EB, 2, 0x00CB, 2},
    {0x00CC, 0x00EC, 2, 0x00CC, 2}, {0x00CD, 0x00ED, 2, 0x00CD, 2},
    {0x00CE, 0x00EE, 2, 0x00CE, 2}, {0x00CF, 0x00EF, 2, 0x00CF, 2},
    {0x00D0, 0x00F0, 2, 0x00D0, 2}, {0x00D1, 0x00F1, 2, 0x00D1, 2},
    {0x00D2, 0x00F2, 2, 0x00D2, 2}, {0x00D3, 0x00F3, 2, 0x00D3, 2},
    {0x00D4, 0x00F4, 2, 0x00D4, 2}, {0x00D5, 0x00F5, 2, 0x00D5, 2},
    {0x00D6, 0x00F6, 2, 0x00D6, 2}, {0x00D7, 0x00D7, 2, 0x00D7, 2}, // × no case
    {0x00D8, 0x00F8, 2, 0x00D8, 2}, {0x00D9, 0x00F9, 2, 0x00D9, 2},
    {0x00DA, 0x00FA, 2, 0x00DA, 2}, {0x00DB, 0x00FB, 2, 0x00DB, 2},
    {0x00DC, 0x00FC, 2, 0x00DC, 2}, {0x00DD, 0x00FD, 2, 0x00DD, 2},
    {0x00DE, 0x00FE, 2, 0x00DE, 2}, {0x00DF, 0x0053, 2, 0x00DF, 2}, // ß → SS (upper: 2 chars)
};

// Latin Extended-A selected case pairs (U+0100-U+017F).
static const struct case_fold latin_extended_a[] = {
    {0x0100, 0x0101, 2, 0x0100, 2}, {0x0102, 0x0103, 2, 0x0102, 2},
    {0x0104, 0x0105, 2, 0x0104, 2}, {0x0106, 0x0107, 2, 0x0106, 2},
    {0x0108, 0x0109, 2, 0x0108, 2}, {0x010A, 0x010B, 2, 0x010A, 2},
    {0x010C, 0x010D, 2, 0x010C, 2}, {0x010E, 0x010F, 2, 0x010E, 2},
    {0x0110, 0x0111, 2, 0x0110, 2}, {0x0112, 0x0113, 2, 0x0112, 2},
    {0x0114, 0x0115, 2, 0x0114, 2}, {0x0116, 0x0117, 2, 0x0116, 2},
    {0x0118, 0x0119, 2, 0x0118, 2}, {0x011A, 0x011B, 2, 0x011A, 2},
    {0x011C, 0x011D, 2, 0x011C, 2}, {0x011E, 0x011F, 2, 0x011E, 2},
    {0x0120, 0x0121, 2, 0x0120, 2}, {0x0122, 0x0123, 2, 0x0122, 2},
    {0x0124, 0x0125, 2, 0x0124, 2}, {0x0126, 0x0127, 2, 0x0126, 2},
    {0x0128, 0x0129, 2, 0x0128, 2}, {0x012A, 0x012B, 2, 0x012A, 2},
    {0x012C, 0x012D, 2, 0x012C, 2}, {0x012E, 0x012F, 2, 0x012E, 2},
    {0x0130, 0x0069, 1, 0x0130, 2}, // İ → i̇ (i + combining dot, 2 bytes lower)
    {0x0132, 0x0133, 2, 0x0132, 2}, {0x0134, 0x0135, 2, 0x0134, 2},
    {0x0136, 0x0137, 2, 0x0136, 2}, {0x0139, 0x013A, 2, 0x0139, 2},
    {0x013B, 0x013C, 2, 0x013B, 2}, {0x013D, 0x013E, 2, 0x013D, 2},
    {0x013F, 0x013F, 2, 0x013F, 2}, {0x0141, 0x0142, 2, 0x0141, 2},
    {0x0143, 0x0144, 2, 0x0143, 2}, {0x0145, 0x0146, 2, 0x0145, 2},
    {0x0147, 0x0148, 2, 0x0147, 2}, {0x0149, 0x0149, 2, 0x0149, 2}, // ļ no upper
    {0x014C, 0x014D, 2, 0x014C, 2}, {0x014E, 0x014F, 2, 0x014E, 2},
    {0x0150, 0x0151, 2, 0x0150, 2}, {0x0152, 0x0153, 2, 0x0152, 2},
    {0x0154, 0x0155, 2, 0x0154, 2}, {0x0156, 0x0157, 2, 0x0156, 2},
    {0x0158, 0x0159, 2, 0x0158, 2}, {0x015A, 0x015B, 2, 0x015A, 2},
    {0x015C, 0x015D, 2, 0x015C, 2}, {0x015E, 0x015F, 2, 0x015E, 2},
    {0x0160, 0x0161, 2, 0x0160, 2}, {0x0162, 0x0163, 2, 0x0162, 2},
    {0x0164, 0x0165, 2, 0x0164, 2}, {0x0166, 0x0167, 2, 0x0166, 2},
    {0x0168, 0x0169, 2, 0x0168, 2}, {0x016A, 0x016B, 2, 0x016A, 2},
    {0x016C, 0x016D, 2, 0x016C, 2}, {0x016E, 0x016F, 2, 0x016E, 2},
    {0x0170, 0x0171, 2, 0x0170, 2}, {0x0172, 0x0173, 2, 0x0172, 2},
    {0x0174, 0x0175, 2, 0x0174, 2}, {0x0176, 0x0177, 2, 0x0176, 2},
    {0x0178, 0x00FF, 2, 0x0178, 2}, // Ÿ → ÿ
};

// Greek case pairs (U+0391-U+03C9).
static const struct case_fold greek[] = {
    {0x0391, 0x03B1, 2, 0x0391, 2}, {0x0392, 0x03B2, 2, 0x0392, 2},
    {0x0393, 0x03B3, 2, 0x0393, 2}, {0x0394, 0x03B4, 2, 0x0394, 2},
    {0x0395, 0x03B5, 2, 0x0395, 2}, {0x0396, 0x03B6, 2, 0x0396, 2},
    {0x0397, 0x03B7, 2, 0x0397, 2}, {0x0398, 0x03B8, 2, 0x0398, 2},
    {0x0399, 0x03B9, 2, 0x0399, 2}, {0x039A, 0x03BA, 2, 0x039A, 2},
    {0x039B, 0x03BB, 2, 0x039B, 2}, {0x039C, 0x03BC, 2, 0x039C, 2},
    {0x039D, 0x03BD, 2, 0x039D, 2}, {0x039E, 0x03BE, 2, 0x039E, 2},
    {0x039F, 0x03BF, 2, 0x039F, 2}, {0x03A0, 0x03C0, 2, 0x03A0, 2},
    {0x03A1, 0x03C1, 2, 0x03A1, 2}, {0x03A3, 0x03C3, 2, 0x03A3, 2}, // Σ → σ
    {0x03A4, 0x03C4, 2, 0x03A4, 2}, {0x03A5, 0x03C5, 2, 0x03A5, 2},
    {0x03A6, 0x03C6, 2, 0x03A6, 2}, {0x03A7, 0x03C7, 2, 0x03A7, 2},
    {0x03A8, 0x03C8, 2, 0x03A8, 2}, {0x03A9, 0x03C9, 2, 0x03A9, 2},
    {0x03AA, 0x03CA, 2, 0x03AA, 2}, {0x03AB, 0x03BB, 2, 0x03AB, 2},
    {0x0386, 0x03AC, 2, 0x0386, 2}, {0x0388, 0x03AD, 2, 0x0388, 2},
    {0x0389, 0x03AE, 2, 0x0389, 2}, {0x038A, 0x03AF, 2, 0x038A, 2},
    {0x038C, 0x03CC, 2, 0x038C, 2}, {0x038E, 0x03CD, 2, 0x038E, 2},
    {0x038F, 0x03CF, 2, 0x038F, 2},
    {0x03B1, 0x03B1, 2, 0x0391, 2}, {0x03B2, 0x03B2, 2, 0x0392, 2},
    {0x03B3, 0x03B3, 2, 0x0393, 2}, {0x03B4, 0x03B4, 2, 0x0394, 2},
    {0x03B5, 0x03B5, 2, 0x0395, 2}, {0x03B6, 0x03B6, 2, 0x0396, 2},
    {0x03B7, 0x03B7, 2, 0x0397, 2}, {0x03B8, 0x03B8, 2, 0x0398, 2},
    {0x03B9, 0x03B9, 2, 0x0399, 2}, {0x03BA, 0x03BA, 2, 0x039A, 2},
    {0x03BB, 0x03BB, 2, 0x039B, 2}, {0x03BC, 0x03BC, 2, 0x039C, 2},
    {0x03BD, 0x03BD, 2, 0x039D, 2}, {0x03BE, 0x03BE, 2, 0x039E, 2},
    {0x03BF, 0x03BF, 2, 0x039F, 2}, {0x03C0, 0x03C0, 2, 0x03A0, 2},
    {0x03C1, 0x03C1, 2, 0x03A1, 2}, {0x03C3, 0x03C3, 2, 0x03A3, 2}, // σ → Σ
    {0x03C2, 0x03C2, 2, 0x03A3, 2}, // ς → Σ
    {0x03C4, 0x03C4, 2, 0x03A4, 2}, {0x03C5, 0x03C5, 2, 0x03A5, 2},
    {0x03C6, 0x03C6, 2, 0x03A6, 2}, {0x03C7, 0x03C7, 2, 0x03A7, 2},
    {0x03C8, 0x03C8, 2, 0x03A8, 2}, {0x03C9, 0x03C9, 2, 0x03A9, 2},
    {0x03CA, 0x03CA, 2, 0x03AA, 2}, {0x03CB, 0x03CB, 2, 0x03AB, 2},
    {0x03CC, 0x03CC, 2, 0x038C, 2}, {0x03CD, 0x03CD, 2, 0x038E, 2},
    {0x03CE, 0x03CE, 2, 0x038F, 2},
};

// Cyrillic case pairs (U+0410-U+044F).
static const struct case_fold cyrillic[] = {
    {0x0410, 0x0430, 2, 0x0410, 2}, {0x0411, 0x0431, 2, 0x0411, 2},
    {0x0412, 0x0432, 2, 0x0412, 2}, {0x0413, 0x0433, 2, 0x0413, 2},
    {0x0414, 0x0434, 2, 0x0414, 2}, {0x0415, 0x0435, 2, 0x0415, 2},
    {0x0401, 0x0451, 2, 0x0401, 2}, // Ё ↔ ё
    {0x0416, 0x0436, 2, 0x0416, 2}, {0x0417, 0x0437, 2, 0x0417, 2},
    {0x0418, 0x0438, 2, 0x0418, 2}, {0x0419, 0x0439, 2, 0x0419, 2},
    {0x041A, 0x043A, 2, 0x041A, 2}, {0x041B, 0x043B, 2, 0x041B, 2},
    {0x041C, 0x043C, 2, 0x041C, 2}, {0x041D, 0x043D, 2, 0x041D, 2},
    {0x041E, 0x043E, 2, 0x041E, 2}, {0x041F, 0x043F, 2, 0x041F, 2},
    {0x0420, 0x0440, 2, 0x0420, 2}, {0x0421, 0x0441, 2, 0x0421, 2},
    {0x0422, 0x0442, 2, 0x0422, 2}, {0x0423, 0x0443, 2, 0x0423, 2},
    {0x0424, 0x0444, 2, 0x0424, 2}, {0x0425, 0x0445, 2, 0x0425, 2},
    {0x0426, 0x0446, 2, 0x0426, 2}, {0x0427, 0x0447, 2, 0x0427, 2},
    {0x0428, 0x0448, 2, 0x0428, 2}, {0x0429, 0x0449, 2, 0x0429, 2},
    {0x042A, 0x044A, 2, 0x042A, 2}, {0x042B, 0x044B, 2, 0x042B, 2},
    {0x042C, 0x044C, 2, 0x042C, 2}, {0x042D, 0x044D, 2, 0x042D, 2},
    {0x042E, 0x044E, 2, 0x042E, 2}, {0x042F, 0x044F, 2, 0x042F, 2},
    {0x0430, 0x0430, 2, 0x0410, 2}, {0x0431, 0x0431, 2, 0x0411, 2},
    {0x0432, 0x0432, 2, 0x0412, 2}, {0x0433, 0x0433, 2, 0x0413, 2},
    {0x0434, 0x0434, 2, 0x0414, 2}, {0x0435, 0x0435, 2, 0x0415, 2},
    {0x0451, 0x0451, 2, 0x0401, 2}, // ё → Ё
    {0x0436, 0x0436, 2, 0x0416, 2}, {0x0437, 0x0437, 2, 0x0417, 2},
    {0x0438, 0x0438, 2, 0x0418, 2}, {0x0439, 0x0439, 2, 0x0419, 2},
    {0x043A, 0x043A, 2, 0x041A, 2}, {0x043B, 0x043B, 2, 0x041B, 2},
    {0x043C, 0x043C, 2, 0x041C, 2}, {0x043D, 0x043D, 2, 0x041D, 2},
    {0x043E, 0x043E, 2, 0x041E, 2}, {0x043F, 0x043F, 2, 0x041F, 2},
    {0x0440, 0x0440, 2, 0x0420, 2}, {0x0441, 0x0441, 2, 0x0421, 2},
    {0x0442, 0x0442, 2, 0x0422, 2}, {0x0443, 0x0443, 2, 0x0423, 2},
    {0x0444, 0x0444, 2, 0x0424, 2}, {0x0445, 0x0445, 2, 0x0425, 2},
    {0x0446, 0x0446, 2, 0x0426, 2}, {0x0447, 0x0447, 2, 0x0427, 2},
    {0x0448, 0x0448, 2, 0x0428, 2}, {0x0449, 0x0449, 2, 0x0429, 2},
    {0x044A, 0x044A, 2, 0x042A, 2}, {0x044B, 0x044B, 2, 0x042B, 2},
    {0x044C, 0x044C, 2, 0x042C, 2}, {0x044D, 0x044D, 2, 0x042D, 2},
    {0x044E, 0x044E, 2, 0x042E, 2}, {0x044F, 0x044F, 2, 0x042F, 2},
};

// Linear search a sorted case_fold array by cp. Returns index or -1.
static inline int case_fold_find(const struct case_fold *table, size_t n, uint32_t cp) {
    size_t lo = 0, hi = n;
    while (lo < hi) {
        size_t mid = (lo + hi) / 2;
        if (table[mid].cp < cp) lo = mid + 1;
        else if (table[mid].cp > cp) hi = mid;
        else return (int)mid;
    }
    return -1;
}

// Map a Unicode code point to its lowercase equivalent. Writes UTF-8
// bytes into `out`, returns bytes written. Returns 0 if no mapping.
static inline size_t zz_unicode_tolower(uint32_t cp, char *out) {
    // ASCII fast path
    if (cp >= 'A' && cp <= 'Z') { out[0] = (char)(cp + 32); return 1; }
    // Latin-1 Supplement: most uppercase→lowercase is +0x20, except
    // × (0x00D7, no case) and ÿ (0x00FF → U+0178 Ÿ, handled below).
    if (cp >= 0x00C0 && cp <= 0x00DE && cp != 0x00D7) {
        out[0] = (char)(0xC0 | ((cp + 32) >> 6));
        out[1] = (char)(0x80 | ((cp + 32) & 0x3F));
        return 2;
    }
    // ÿ (U+00FF) → Ÿ (U+0178)
    if (cp == 0x00FF) { out[0] = 0xC5; out[1] = 0xB8; return 2; }
    // Latin Extended-A
    if (cp >= 0x0100 && cp <= 0x017F) {
        int idx = case_fold_find(latin_extended_a, sizeof(latin_extended_a)/sizeof(latin_extended_a[0]), cp);
        if (idx >= 0) {
            return zz_utf8_encode(latin_extended_a[idx].lower, out);
        }
        return 0;
    }
    // Greek
    if (cp >= 0x0386 && cp <= 0x03CE) {
        int idx = case_fold_find(greek, sizeof(greek)/sizeof(greek[0]), cp);
        if (idx >= 0) {
            return zz_utf8_encode(greek[idx].lower, out);
        }
        return 0;
    }
    // Cyrillic
    if (cp >= 0x0400 && cp <= 0x04FF) {
        int idx = case_fold_find(cyrillic, sizeof(cyrillic)/sizeof(cyrillic[0]), cp);
        if (idx >= 0) {
            return zz_utf8_encode(cyrillic[idx].lower, out);
        }
        return 0;
    }
    return 0;
}

// Map a Unicode code point to its uppercase equivalent.
static inline size_t zz_unicode_toupper(uint32_t cp, char *out) {
    // ASCII fast path
    if (cp >= 'a' && cp <= 'z') { out[0] = (char)(cp - 32); return 1; }
    // Latin-1 Supplement: most lowercase→uppercase is -0x20, except
    // ÷ (0x00F7, no case), ß (0x00DF → "SS", 2 chars), and Ÿ (U+0178, handled below).
    if (cp >= 0x00E0 && cp <= 0x00FE && cp != 0x00F7) {
        if (cp == 0x00DF) { out[0] = 'S'; out[1] = 'S'; return 2; } // ß → SS
        out[0] = (char)(0xC0 | ((cp - 32) >> 6));
        out[1] = (char)(0x80 | ((cp - 32) & 0x3F));
        return 2;
    }
    // Latin Extended-A
    if (cp >= 0x0100 && cp <= 0x017F) {
        int idx = case_fold_find(latin_extended_a, sizeof(latin_extended_a)/sizeof(latin_extended_a[0]), cp);
        if (idx >= 0) {
            return zz_utf8_encode(latin_extended_a[idx].upper, out);
        }
        return 0;
    }
    // Greek
    if (cp >= 0x0386 && cp <= 0x03CE) {
        int idx = case_fold_find(greek, sizeof(greek)/sizeof(greek[0]), cp);
        if (idx >= 0) {
            return zz_utf8_encode(greek[idx].upper, out);
        }
        return 0;
    }
    // Cyrillic
    if (cp >= 0x0400 && cp <= 0x04FF) {
        int idx = case_fold_find(cyrillic, sizeof(cyrillic)/sizeof(cyrillic[0]), cp);
        if (idx >= 0) {
            return zz_utf8_encode(cyrillic[idx].upper, out);
        }
        return 0;
    }
    return 0;
}

// str.lower(s) — lowercase copy with full Unicode case folding.
zz_value zz_str_lower(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) return s;
    const unsigned char *src = (const unsigned char *)zz_str_ptr(s.s);
    size_t srclen = s.s->len;

    // Pass 1: compute output byte length.
    size_t outlen = 0;
    size_t i = 0;
    while (i < srclen) {
        size_t slen;
        uint32_t cp = zz_utf8_decode(src + i, srclen - i, &slen);
        i += slen;
        if (cp >= 'A' && cp <= 'Z') {
            outlen += 1;
        } else if (cp >= 0x00C0 && cp <= 0x00DE && cp != 0x00D7) {
            outlen += 2; // Latin-1 uppercase → lowercase, 2 bytes each
        } else if (cp == 0x00FF) {
            outlen += 2; // ÿ → Ÿ (U+0178, 2 bytes)
        } else if (cp >= 0x0100 && cp <= 0x017F) {
            int idx = case_fold_find(latin_extended_a, sizeof(latin_extended_a)/sizeof(latin_extended_a[0]), cp);
            if (idx >= 0) outlen += latin_extended_a[idx].lower_len;
            else outlen += slen;
        } else if (cp >= 0x0386 && cp <= 0x03CE) {
            int idx = case_fold_find(greek, sizeof(greek)/sizeof(greek[0]), cp);
            if (idx >= 0) outlen += greek[idx].lower_len;
            else outlen += slen;
        } else if (cp >= 0x0400 && cp <= 0x04FF) {
            int idx = case_fold_find(cyrillic, sizeof(cyrillic)/sizeof(cyrillic[0]), cp);
            if (idx >= 0) outlen += cyrillic[idx].lower_len;
            else outlen += slen;
        } else {
            outlen += slen;
        }
    }

    zz_str *out = str_alloc(outlen);
    char *w = zz_str_ptr(out);
    i = 0;
    while (i < srclen) {
        size_t slen;
        uint32_t cp = zz_utf8_decode(src + i, srclen - i, &slen);
        i += slen;
        size_t n = zz_unicode_tolower(cp, w);
        if (n == 0) { memcpy(w, src + i - slen, slen); w += slen; }
        else w += n;
    }
    w[0] = '\0';
    return (zz_value){ZZ_STR, {.s = out}};
}

// str.upper(s) — uppercase copy with full Unicode case folding.
zz_value zz_str_upper(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) return s;
    const unsigned char *src = (const unsigned char *)zz_str_ptr(s.s);
    size_t srclen = s.s->len;

    size_t outlen = 0;
    size_t i = 0;
    while (i < srclen) {
        size_t slen;
        uint32_t cp = zz_utf8_decode(src + i, srclen - i, &slen);
        i += slen;
        if (cp >= 'a' && cp <= 'z') {
            outlen += 1;
        } else if (cp == 0x00DF) {
            outlen += 2; // ß → SS
        } else if (cp >= 0x00E0 && cp <= 0x00FE && cp != 0x00F7) {
            outlen += 2; // Latin-1 lowercase → uppercase (or ß→SS), 2 bytes each
        } else if (cp == 0x00FF) {
            outlen += 2; // ÿ → Ÿ (U+0178, 2 bytes)
        } else if (cp >= 0x0100 && cp <= 0x017F) {
            int idx = case_fold_find(latin_extended_a, sizeof(latin_extended_a)/sizeof(latin_extended_a[0]), cp);
            if (idx >= 0) outlen += latin_extended_a[idx].upper_len;
            else outlen += slen;
        } else if (cp >= 0x0386 && cp <= 0x03CE) {
            int idx = case_fold_find(greek, sizeof(greek)/sizeof(greek[0]), cp);
            if (idx >= 0) outlen += greek[idx].upper_len;
            else outlen += slen;
        } else if (cp >= 0x0400 && cp <= 0x04FF) {
            int idx = case_fold_find(cyrillic, sizeof(cyrillic)/sizeof(cyrillic[0]), cp);
            if (idx >= 0) outlen += cyrillic[idx].upper_len;
            else outlen += slen;
        } else {
            outlen += slen;
        }
    }

    zz_str *out = str_alloc(outlen);
    char *w = zz_str_ptr(out);
    i = 0;
    while (i < srclen) {
        size_t slen;
        uint32_t cp = zz_utf8_decode(src + i, srclen - i, &slen);
        i += slen;
        size_t n = zz_unicode_toupper(cp, w);
        if (n == 0) {
            if (cp == 0x00DF) { w[0] = 'S'; w[1] = 'S'; w += 2; }
            else { memcpy(w, src + i - slen, slen); w += slen; }
        }
        else w += n;
    }
    w[0] = '\0';
    return (zz_value){ZZ_STR, {.s = out}};
}

// str.replace(s, old, new) — replace all occurrences.
zz_value zz_str_replace(zz_value s, zz_value old_s, zz_value new_s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || old_s.tag != ZZ_STR || new_s.tag != ZZ_STR) return s;
    const char *src = zz_str_ptr(s.s);
    size_t src_len = s.s->len;
    const char *old_str = zz_str_ptr(old_s.s);
    size_t old_len = old_s.s->len;
    const char *new_str = zz_str_ptr(new_s.s);
    size_t new_len = new_s.s->len;
    if (old_len == 0) {
        // Rust str::replace("", new): insert new before each char and at
        // the end.  Count UTF-8 characters first (char count, not bytes).
        size_t nchars = 0;
        size_t i = 0;
        while (i < src_len) {
            size_t slen;
            (void)zz_utf8_decode((const unsigned char *)(src + i), src_len - i, &slen);
            i += slen;
            nchars++;
        }
        // Guard against size_t overflow: (nchars + 1) * new_len + src_len.
        if (new_len > 0 && nchars + 1 > SIZE_MAX / new_len) {
            fprintf(stderr, "zz error: string replace overflow\n");
            exit(1);
        }
        size_t out_len = (nchars + 1) * new_len;
        if (out_len > SIZE_MAX - src_len) {
            fprintf(stderr, "zz error: string replace overflow\n");
            exit(1);
        }
        out_len += src_len;
        zz_str *out = str_alloc(out_len);
        char *w = zz_str_ptr(out);
        i = 0;
        while (i < src_len) {
            size_t slen;
            (void)zz_utf8_decode((const unsigned char *)(src + i), src_len - i, &slen);
            memcpy(w, new_str, new_len);
            w += new_len;
            memcpy(w, src + i, slen);
            w += slen;
            i += slen;
        }
        memcpy(w, new_str, new_len);
        w += new_len;
        w[0] = '\0';
        return (zz_value){ZZ_STR, {.s = out}};
    }
    // Count occurrences.
    size_t count = 0;
    for (size_t i = 0; i + old_len <= src_len; i++) {
        if (memcmp(src + i, old_str, old_len) == 0) { count++; i += old_len - 1; }
    }
    if (count == 0) return zz_clone(s);
    size_t out_len = src_len + count * (new_len > old_len ? new_len - old_len : 0) - count * old_len + count * new_len;
    // More precise: out_len = src_len - count*old_len + count*new_len
    out_len = src_len - count * old_len + count * new_len;
    zz_str *out = str_alloc(out_len);
    size_t pos = 0;
    for (size_t i = 0; i < src_len;) {
        if (i + old_len <= src_len && memcmp(src + i, old_str, old_len) == 0) {
            memcpy(zz_str_ptr(out) + pos, new_str, new_len);
            pos += new_len;
            i += old_len;
        } else {
            zz_str_ptr(out)[pos++] = src[i++];
        }
    }
    zz_str_ptr(out)[out_len] = '\0';
    return (zz_value){ZZ_STR, {.s = out}};
}

// memchr-skip search core: jump to the next first-needle-byte, then
// the caller verifies with memcmp. Portable C89 + memchr, near-memmem speed
// for short needles (the common case).
static const char *scan_skip(const char *h, const char *hend, char first) {
    const char *hit = (const char *)memchr(h, first, (size_t)(hend - h));
    return hit ? hit : hend;
}

// str.count(s, sub) — non-overlapping occurrences, no allocation.
// Empty sub counts chars+1 (matches the split-based version it replaces).
zz_value zz_str_count(zz_value s, zz_value sub, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR) return (zz_value){ZZ_INT, {.i = 0}};
    const char *src = zz_str_ptr(s.s);
    size_t src_len = s.s->len;
    const char *needle = zz_str_ptr(sub.s);
    size_t needle_len = sub.s->len;
    if (needle_len == 0) return (zz_value){ZZ_INT, {.i = (int64_t)zz_str_char_len(s.s) + 1}};
    int64_t n = 0;
    const char *p = src;
    const char *end = src + src_len;
    while (p + needle_len <= end) {
        p = scan_skip(p, end, needle[0]);
        if (p + needle_len > end) break;
        if (memcmp(p, needle, needle_len) == 0) {
            n++;
            p += needle_len;
        } else {
            p++;
        }
    }
    return (zz_value){ZZ_INT, {.i = n}};
}

// str.contains(s, sub) — check if s contains sub.
zz_value zz_str_contains(zz_value s, zz_value sub, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR) return (zz_value){ZZ_BOOL, {.b = false}};
    const char *src = zz_str_ptr(s.s);
    size_t src_len = s.s->len;
    const char *needle = zz_str_ptr(sub.s);
    size_t needle_len = sub.s->len;
    if (needle_len == 0) return (zz_value){ZZ_BOOL, {.b = true}};
    const char *end = src + src_len;
    const char *p = src;
    while (p + needle_len <= end) {
        p = scan_skip(p, end, needle[0]);
        if (p + needle_len > end) break;
        if (memcmp(p, needle, needle_len) == 0) return (zz_value){ZZ_BOOL, {.b = true}};
        p++;
    }
    return (zz_value){ZZ_BOOL, {.b = false}};
}

// Byte-offset search helpers. Contract is byte offsets (O(1) per call,
// backend-identical on every input); matches can only start at char
// boundaries, so non-boundary positions snap (ceil for find, floor for
// rfind/tail checks) and empty patterns return the clamped position.
static size_t snap_fwd(const char *p, size_t len, size_t pos) {
    while (pos < len && ((unsigned char)p[pos] & 0xC0) == 0x80) pos++;
    return pos;
}

static size_t snap_bwd(const char *p, size_t pos) {
    while (pos > 0 && ((unsigned char)p[pos] & 0xC0) == 0x80) pos--;
    return pos;
}

static int64_t find_from(zz_value s, zz_value sub, int64_t from) {
    const char *src = zz_str_ptr(s.s);
    size_t src_len = s.s->len;
    const char *needle = zz_str_ptr(sub.s);
    size_t needle_len = sub.s->len;
    int64_t start = from < 0 ? 0 : from;
    if ((uint64_t)start > src_len) start = (int64_t)src_len;
    size_t base = snap_fwd(src, src_len, (size_t)start);
    if (needle_len == 0) return (int64_t)base;
    if (base >= src_len) return -1;
    const char *end = src + src_len;
    const char *p = src + base;
    while (p + needle_len <= end) {
        p = scan_skip(p, end, needle[0]);
        if (p + needle_len > end) break;
        if (memcmp(p, needle, needle_len) == 0) return (int64_t)(p - src);
        p++;
    }
    return -1;
}

static int64_t rfind_from(zz_value s, zz_value sub, int64_t from) {
    const char *src = zz_str_ptr(s.s);
    size_t src_len = s.s->len;
    const char *needle = zz_str_ptr(sub.s);
    size_t needle_len = sub.s->len;
    int64_t end_c = from < 0 ? 0 : from;
    if ((uint64_t)end_c > src_len) end_c = (int64_t)src_len;
    size_t end = snap_bwd(src, (size_t)end_c);
    if (needle_len == 0) return (int64_t)end;
    int64_t best = -1;
    const char *fin = src + src_len;
    const char *p = src;
    while (p + needle_len <= fin) {
        p = scan_skip(p, fin, needle[0]);
        if (p + needle_len > fin) break;
        if ((size_t)(p - src) > end) break;
        if (memcmp(p, needle, needle_len) == 0) best = (int64_t)(p - src);
        p++;
    }
    return best;
}

// str.find(s, sub, from) — first match at/after byte offset `from`.
zz_value zz_str_find(zz_value s, zz_value sub, zz_value from, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR) return (zz_value){ZZ_INT, {.i = -1}};
    int64_t f = from.tag == ZZ_INT ? from.i : 0;
    return (zz_value){ZZ_INT, {.i = find_from(s, sub, f)}};
}

// str.rfind(s, sub, from) — last match starting at/before `from`.
zz_value zz_str_rfind(zz_value s, zz_value sub, zz_value from, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR) return (zz_value){ZZ_INT, {.i = -1}};
    int64_t f = from.tag == ZZ_INT ? from.i : 0;
    return (zz_value){ZZ_INT, {.i = rfind_from(s, sub, f)}};
}

// Bounded scans: never read past `end`, so per-line use stays O(line).
// Empty patterns: find/rfind return the clamped start, count returns 0.
static void clamp_span_c(int64_t len, int64_t start, int64_t end, size_t *s, size_t *e) {
    int64_t a = start < 0 ? 0 : start;
    int64_t b = end < 0 ? 0 : end;
    if (a > len) a = len;
    if (b > len) b = len;
    if (b < a) b = a;
    *s = (size_t)a;
    *e = (size_t)b;
}

zz_value zz_str_find_in(zz_value s, zz_value sub, zz_value start, zz_value end, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR || start.tag != ZZ_INT || end.tag != ZZ_INT)
        return (zz_value){ZZ_INT, {.i = -1}};
    const char *src = zz_str_ptr(s.s);
    const char *needle = zz_str_ptr(sub.s);
    size_t needle_len = sub.s->len;
    size_t lo, hi;
    clamp_span_c((int64_t)s.s->len, start.i, end.i, &lo, &hi);
    if (needle_len == 0) return (zz_value){ZZ_INT, {.i = (int64_t)lo}};
    const char *fin = src + hi;
    const char *p = src + lo;
    while (p + needle_len <= fin) {
        p = scan_skip(p, fin, needle[0]);
        if (p + needle_len > fin) break;
        if (memcmp(p, needle, needle_len) == 0) return (zz_value){ZZ_INT, {.i = (int64_t)(p - src)}};
        p++;
    }
    return (zz_value){ZZ_INT, {.i = -1}};
}

zz_value zz_str_rfind_in(zz_value s, zz_value sub, zz_value start, zz_value end, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR || start.tag != ZZ_INT || end.tag != ZZ_INT)
        return (zz_value){ZZ_INT, {.i = -1}};
    const char *src = zz_str_ptr(s.s);
    const char *needle = zz_str_ptr(sub.s);
    size_t needle_len = sub.s->len;
    size_t lo, hi;
    clamp_span_c((int64_t)s.s->len, start.i, end.i, &lo, &hi);
    if (needle_len == 0) return (zz_value){ZZ_INT, {.i = (int64_t)hi}};
    const char *fin = src + hi;
    const char *p = src + lo;
    int64_t best = -1;
    while (p + needle_len <= fin) {
        p = scan_skip(p, fin, needle[0]);
        if (p + needle_len > fin) break;
        if (memcmp(p, needle, needle_len) == 0) best = (int64_t)(p - src);
        p++;
    }
    return (zz_value){ZZ_INT, {.i = best}};
}

zz_value zz_str_count_in(zz_value s, zz_value sub, zz_value start, zz_value end, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR || start.tag != ZZ_INT || end.tag != ZZ_INT)
        return (zz_value){ZZ_INT, {.i = 0}};
    const char *src = zz_str_ptr(s.s);
    const char *needle = zz_str_ptr(sub.s);
    size_t needle_len = sub.s->len;
    size_t lo, hi;
    clamp_span_c((int64_t)s.s->len, start.i, end.i, &lo, &hi);
    if (needle_len == 0) return (zz_value){ZZ_INT, {.i = 0}};
    const char *fin = src + hi;
    const char *p = src + lo;
    int64_t n = 0;
    while (p + needle_len <= fin) {
        p = scan_skip(p, fin, needle[0]);
        if (p + needle_len > fin) break;
        if (memcmp(p, needle, needle_len) == 0) {
            n++;
            p += needle_len;
        } else {
            p++;
        }
    }
    return (zz_value){ZZ_INT, {.i = n}};
}

// str.starts_with_at(s, sub, pos)// str.starts_with_at(s, sub, pos) — match at byte offset, else false.
// Both window edges must sit on char boundaries (a partial char can
// never equal a valid pattern's bytes).
zz_value zz_str_starts_with_at(zz_value s, zz_value sub, zz_value pos, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR || pos.tag != ZZ_INT) return (zz_value){ZZ_BOOL, {.b = false}};
    size_t n = sub.s->len;
    if (n == 0) return (zz_value){ZZ_BOOL, {.b = false}};
    if (pos.i < 0 || (uint64_t)pos.i + n > s.s->len) return (zz_value){ZZ_BOOL, {.b = false}};
    size_t base = (size_t)pos.i;
    const char *src = zz_str_ptr(s.s);
    if (snap_bwd(src, base) != base || snap_bwd(src, base + n) != base + n)
        return (zz_value){ZZ_BOOL, {.b = false}};
    return (zz_value){ZZ_BOOL, {.b = memcmp(src + base, zz_str_ptr(sub.s), n) == 0}};
}

// str.ends_with_at(s, sub, pos) — match ending at byte offset `pos`.
zz_value zz_str_ends_with_at(zz_value s, zz_value sub, zz_value pos, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || sub.tag != ZZ_STR || pos.tag != ZZ_INT) return (zz_value){ZZ_BOOL, {.b = false}};
    size_t n = sub.s->len;
    if (n == 0) return (zz_value){ZZ_BOOL, {.b = false}};
    if (pos.i < 0 || (uint64_t)pos.i > s.s->len || (uint64_t)pos.i < n) return (zz_value){ZZ_BOOL, {.b = false}};
    size_t base = (size_t)pos.i - n;
    const char *src = zz_str_ptr(s.s);
    if (snap_bwd(src, base) != base || snap_bwd(src, (size_t)pos.i) != (size_t)pos.i)
        return (zz_value){ZZ_BOOL, {.b = false}};
    return (zz_value){ZZ_BOOL, {.b = memcmp(src + base, zz_str_ptr(sub.s), n) == 0}};
}

// Width of whitespace at d[pos] (0 if none): ASCII ws plus the
// Unicode White_Space sequences. Explicit table so both backends agree
// (never the host trim).
static size_t ws_width_fwd(const unsigned char *d, size_t pos, size_t end) {
    if (pos >= end) return 0;
    unsigned char c = d[pos];
    if (c == ' ' || c == '\t' || c == '\n' || c == '\x0b' || c == '\x0c' || c == '\r') return 1;
    if (c == 0xC2 && pos + 1 < end && (d[pos + 1] == 0x85 || d[pos + 1] == 0xA0)) return 2;
    if (c == 0xE1 && pos + 2 < end && d[pos + 1] == 0x9A && d[pos + 2] == 0x80) return 3;
    if (c == 0xE2 && pos + 2 < end && d[pos + 1] == 0x80) {
        unsigned char e = d[pos + 2];
        if ((e >= 0x80 && e <= 0x8A) || e == 0xA8 || e == 0xA9 || e == 0xAF) return 3;
    }
    if (c == 0xE2 && pos + 2 < end && d[pos + 1] == 0x81 && d[pos + 2] == 0x9F) return 3;
    if (c == 0xE3 && pos + 2 < end && d[pos + 1] == 0x80 && d[pos + 2] == 0x80) return 3;
    return 0;
}

static size_t ws_width_bwd(const unsigned char *d, size_t s, size_t end) {
    if (end <= s) return 0;
    unsigned char c = d[end - 1];
    if (c == ' ' || c == '\t' || c == '\n' || c == '\x0b' || c == '\x0c' || c == '\r') return 1;
    if (end - s >= 2 && d[end - 2] == 0xC2 && (c == 0x85 || c == 0xA0)) return 2;
    if (end - s >= 3 && d[end - 3] == 0xE1 && d[end - 2] == 0x9A && c == 0x80) return 3;
    if (end - s >= 3 && d[end - 3] == 0xE2 && d[end - 2] == 0x80) {
        if ((c >= 0x80 && c <= 0x8A) || c == 0xA8 || c == 0xA9 || c == 0xAF) return 3;
    }
    if (end - s >= 3 && d[end - 3] == 0xE2 && d[end - 2] == 0x81 && c == 0x9F) return 3;
    if (end - s >= 3 && d[end - 3] == 0xE3 && d[end - 2] == 0x80 && c == 0x80) return 3;
    return 0;
}

// str.bytes(s) — UTF-8 bytes as plain ints (one copy).
zz_value zz_str_bytes(zz_value s, int *err) {
    (void)err;
    zz_value arr = zz_array_new();
    if (s.tag != ZZ_STR) return arr;
    const unsigned char *d = (const unsigned char *)zz_str_ptr(s.s);
    int sub_err = 0;
    for (size_t i = 0; i < s.s->len; i++) {
        zz_vec_append(arr, (zz_value){ZZ_INT, {.i = (int64_t)d[i]}}, &sub_err);
    }
    return arr;
}

// str.byte_len(s) — byte length (len() counts chars).
zz_value zz_str_byte_len(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || !s.s) return (zz_value){ZZ_INT, {.i = 0}};
    return (zz_value){ZZ_INT, {.i = (int64_t)s.s->len}};
}

// ord(ch) — codepoint of a single-character string (#276, #263).
// Empty and multi-character inputs are hard errors, mirroring the VM.
// Invalid bytes decode to their byte value (unreachable from valid
// strings — the VM's strings are always valid UTF-8 — but never crash).
zz_value zz_ord(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || !s.s) {
        fprintf(stderr, "zz error: `ord` expects a string\n");
        exit(1);
    }
    size_t nchars = zz_str_char_len(s.s);
    if (nchars != 1) {
        if (nchars == 0) {
            fprintf(stderr, "zz error: `ord` expects a single-character string, found an empty string\n");
        } else {
            fprintf(stderr, "zz error: `ord` expects a single-character string, found %zu characters\n", nchars);
        }
        exit(1);
    }
    const unsigned char *d = (const unsigned char *)zz_str_ptr(s.s);
    size_t l = zz_utf8_seq_len(d, s.s->len);
    uint32_t cp;
    if (l == 1) {
        cp = d[0];
    } else {
        // Strict prefix decode (overlongs/surrogates cannot occur in
        // valid strings; decode the well-formed prefix deterministically).
        static const uint32_t masks[] = {0, 0x7F, 0x1F, 0x0F, 0x07};
        cp = d[0] & masks[l];
        for (size_t k = 1; k < l; k++) cp = (cp << 6) | (d[k] & 0x3F);
    }
    return zz_int((int64_t)cp);
}

// chr(cp) — 1-char string for a Unicode scalar value (#263). Surrogates,
// negatives, and values above 0x10FFFF are hard errors on both backends.
zz_value zz_chr(zz_value cp, int *err) {
    (void)err;
    if (cp.tag != ZZ_INT) {
        fprintf(stderr, "zz error: `chr` expects an integer codepoint\n");
        exit(1);
    }
    int64_t n = cp.i;
    if (n < 0 || n > 0x10FFFF || (n >= 0xD800 && n <= 0xDFFF)) {
        fprintf(stderr, "zz error: `chr` expects a Unicode scalar value (0-0x10FFFF, no surrogates), found `%lld`\n", (long long)n);
        exit(1);
    }
    uint32_t u = (uint32_t)n;
    char buf[4];
    size_t len;
    if (u < 0x80) {
        buf[0] = (char)u;
        len = 1;
    } else if (u < 0x800) {
        buf[0] = (char)(0xC0 | (u >> 6));
        buf[1] = (char)(0x80 | (u & 0x3F));
        len = 2;
    } else if (u < 0x10000) {
        buf[0] = (char)(0xE0 | (u >> 12));
        buf[1] = (char)(0x80 | ((u >> 6) & 0x3F));
        buf[2] = (char)(0x80 | (u & 0x3F));
        len = 3;
    } else {
        buf[0] = (char)(0xF0 | (u >> 18));
        buf[1] = (char)(0x80 | ((u >> 12) & 0x3F));
        buf[2] = (char)(0x80 | ((u >> 6) & 0x3F));
        buf[3] = (char)(0x80 | (u & 0x3F));
        len = 4;
    }
    return zz_str_new(buf, len);
}

// bytes.to_str(vs) — strict UTF-8 decode; out-of-range values and
// invalid sequences are .err, identically on VM and AOT.
zz_value zz_bytes_to_str(zz_value vs, int *err) {
    if (vs.tag != ZZ_ARRAY) {
        if (err) *err = 1;
        return zz_unit();
    }
    size_t n = vs.arr->len;
    unsigned char *buf = (unsigned char *)malloc(n > 0 ? n : 1);
    if (!buf) {
        return zz_variant_err(zz_str_static("bytes.to_str: out of memory"));
    }
    for (size_t i = 0; i < n; i++) {
        zz_value v = vs.arr->items[i];
        if (v.tag != ZZ_INT) {
            free(buf);
            if (err) *err = 1;
            return zz_unit();
        }
        if (v.i < 0 || v.i > 255) {
            free(buf);
            char msg[96];
            snprintf(msg, sizeof(msg), "bytes.to_str: value %lld out of range 0-255", (long long)v.i);
            return zz_variant_err(zz_str_new(msg, strlen(msg)));
        }
        buf[i] = (unsigned char)v.i;
    }
    // Strict validation: reject overlongs, surrogates, > U+10FFFF.
    size_t i = 0;
    int ok = 1;
    while (i < n) {
        unsigned char c = buf[i];
        size_t want = 1;
        if (c < 0x80) want = 1;
        else if (c >= 0xC2 && c <= 0xDF) want = 2;
        else if (c >= 0xE0 && c <= 0xEF) want = 3;
        else if (c >= 0xF0 && c <= 0xF4) want = 4;
        else { ok = 0; break; }
        if (i + want > n) { ok = 0; break; }
        for (size_t k = 1; k < want; k++) {
            if ((buf[i + k] & 0xC0) != 0x80) { ok = 0; break; }
        }
        if (!ok) break;
        if (want == 3) {
            if (c == 0xE0 && buf[i + 1] < 0xA0) { ok = 0; break; }
            if (c == 0xED && buf[i + 1] > 0x9F) { ok = 0; break; }
        }
        if (want == 4) {
            if (c == 0xF0 && buf[i + 1] < 0x90) { ok = 0; break; }
            if (c == 0xF4 && buf[i + 1] > 0x8F) { ok = 0; break; }
        }
        i += want;
    }
    if (!ok) {
        free(buf);
        return zz_variant_err(zz_str_static("bytes.to_str: invalid UTF-8"));
    }
    zz_value out = zz_str_new((const char *)buf, n);
    free(buf);
    return zz_variant_ok(out);
}

// bytes.to_ints(b) — opaque byte buffer as plain ints.
zz_value zz_bytes_to_ints(zz_value b, int *err) {
    (void)err;
    zz_value arr = zz_array_new();
    if (b.tag != ZZ_BYTES) return arr;
    const unsigned char *d;
    size_t n;
    zz_bytes_view(b, &d, &n);
    int sub_err = 0;
    for (size_t i = 0; i < n; i++) {
        zz_vec_append(arr, (zz_value){ZZ_INT, {.i = (int64_t)d[i]}}, &sub_err);
    }
    return arr;
}

// bytes.finish(vs) — assemble [int] (0-255) into an opaque byte buffer.
// Out-of-range values are Err (never silently clamped); over 64 MiB is
// Err (same cap as read_exact). Mirrors the VM's bytes_finish exactly.
zz_value zz_bytes_finish(zz_value vs, int *err) {
    (void)err;
    if (vs.tag != ZZ_ARRAY || !vs.arr) {
        return zz_variant_err(zz_str_static("bytes.finish: expected an array of integers"));
    }
    size_t n = vs.arr->len;
    if (n > (size_t)(64 * 1024 * 1024)) {
        char msg[96];
        int m = snprintf(msg, sizeof(msg), "bytes.finish: length %zu exceeds 67108864", n);
        return zz_variant_err(zz_str_owned(copy_cstr(msg, (size_t)m)));
    }
    unsigned char *buf = (unsigned char *)malloc(n > 0 ? n : 1);
    if (!buf) return zz_variant_err(zz_str_static("bytes.finish: out of memory"));
    for (size_t i = 0; i < n; i++) {
        zz_value v = vs.arr->items[i];
        if (v.tag != ZZ_INT) {
            free(buf);
            return zz_variant_err(zz_str_static("bytes.finish: expected an array of integers"));
        }
        if (v.i < 0 || v.i > 255) {
            free(buf);
            char msg[96];
            int m = snprintf(msg, sizeof(msg), "bytes.finish: value %lld out of range 0-255", (long long)v.i);
            return zz_variant_err(zz_str_owned(copy_cstr(msg, (size_t)m)));
        }
        buf[i] = (unsigned char)v.i;
    }
    zz_value out = zz_bytes_new(buf, n);
    free(buf);
    if (out.tag != ZZ_BYTES) {
        return zz_variant_err(zz_str_static("bytes.finish: out of memory"));
    }
    return zz_variant_ok(out);
}

// ---- comment-aware line classifier (str.classify) --------------------
// Strict UTF-8 check shared by bytes.to_str and fs.scan_counts: rejects
// overlongs, surrogates, and values above U+10FFFF (same predicate the
// VM's `str::from_utf8` enforces, so both engines agree on validity).
int zz_utf8_valid(const unsigned char *buf, size_t n) {
    size_t i = 0;
    while (i < n) {
        unsigned char c = buf[i];
        size_t want = 1;
        if (c < 0x80) want = 1;
        else if (c >= 0xC2 && c <= 0xDF) want = 2;
        else if (c >= 0xE0 && c <= 0xEF) want = 3;
        else if (c >= 0xF0 && c <= 0xF4) want = 4;
        else return 0;
        if (i + want > n) return 0;
        for (size_t k = 1; k < want; k++) {
            if ((buf[i + k] & 0xC0) != 0x80) return 0;
        }
        if (want == 3) {
            if (c == 0xE0 && buf[i + 1] < 0xA0) return 0;
            if (c == 0xED && buf[i + 1] > 0x9F) return 0;
        }
        if (want == 4) {
            if (c == 0xF0 && buf[i + 1] < 0x90) return 0;
            if (c == 0xF4 && buf[i + 1] > 0x8F) return 0;
        }
        i += want;
    }
    return 1;
}

// Byte-oriented with ASCII-4 trim ({space, \t, \n, \r}), mirroring the
// split/trim/starts_with native semantics exactly. The ZZ-level reference
// implementation lives in zcc's counter; differential fixtures pin them.
static int cl_is_ws(unsigned char c) {
    return c == ' ' || c == '\t' || c == '\n' || c == '\r';
}

// Blank string spans for quote q (blank_quote semantics).
static void cl_blank_q(unsigned char *buf, size_t s, size_t e, unsigned char q) {
    size_t i = s;
    int inside = 0;
    while (i < e) {
        unsigned char c = buf[i];
        if (c == '\\' && i + 1 < e && (buf[i + 1] == '\\' || buf[i + 1] == q)) {
            buf[i] = ' ';
            buf[i + 1] = ' ';
            i += 2;
            continue;
        }
        if (c == q) {
            inside = !inside;
            i++;
            continue;
        }
        if (inside) buf[i] = ' ';
        i++;
    }
}

zz_value zz_str_classify(zz_value text, zz_value markers, zz_value bstart, zz_value bend, zz_value nested, zz_value whole, int *err) {
    (void)err;
    int64_t lines = 0, code = 0, comments = 0, blanks = 0;
    zz_value arr = zz_array_new();
    int sub_err = 0;
    if (text.tag != ZZ_STR) goto done;
    {
        const unsigned char *d = (const unsigned char *)zz_str_ptr(text.s);
        size_t n = text.s->len;
        // Collect marker strings.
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
        const char *bs = "";
        size_t bsl = 0;
        const char *be = "";
        size_t bel = 0;
        if (bstart.tag == ZZ_STR) {
            bs = zz_str_ptr(bstart.s);
            bsl = bstart.s->len;
        }
        if (bend.tag == ZZ_STR) {
            be = zz_str_ptr(bend.s);
            bel = bend.s->len;
        }
        int isnested = (nested.tag == ZZ_INT && nested.i != 0) || (nested.tag == ZZ_BOOL && nested.b);
        int iswhole = (whole.tag == ZZ_INT && whole.i != 0) || (whole.tag == ZZ_BOOL && whole.b);
        // Line starts.
        // Fast path: no comment syntax at all.
        int nocomment = (bsl == 0);
        for (size_t k = 0; k < nm && nocomment; k++) {
            if (mlen[k] > 0) nocomment = 0;
        }
        size_t pos = 0;
        int in_block = 0;
        int64_t depth = 0;
        // Scratch line buffer, grown as needed.
        unsigned char *scratch = NULL;
        size_t scratch_cap = 0;
        while (pos <= n) {
            if (pos >= n && pos > 0) break;
            size_t le = n;
            for (size_t i = pos; i < n; i++) {
                if (d[i] == '\n') {
                    le = i;
                    break;
                }
            }
            // Empty span only when pos == n (handled above) — count it
            // only as the trailing artifact drop: break, don't count.
            if (pos >= n) break;
            lines++;
            size_t tls = pos;
            while (tls < le && cl_is_ws(d[tls])) tls++;
            size_t the = le;
            while (the > tls && cl_is_ws(d[the - 1])) the--;
            if (tls >= the) {
                blanks++;
            } else if (nocomment) {
                code++;
            } else if (iswhole) {
                int is_bs = (the - tls == bsl && bsl > 0 && memcmp(d + tls, bs, bsl) == 0);
                int is_be = (the - tls == bel && bel > 0 && memcmp(d + tls, be, bel) == 0);
                if (is_bs) {
                    in_block = 1;
                    comments++;
                } else if (is_be) {
                    in_block = 0;
                    comments++;
                } else if (in_block) {
                    comments++;
                } else {
                    int sw = 0;
                    for (size_t k = 0; k < nm && !sw; k++) {
                        if (mlen[k] > 0 && the - tls >= mlen[k] && memcmp(d + tls, mbuf[k], mlen[k]) == 0) sw = 1;
                    }
                    if (sw) comments++;
                    else code++;
                }
            } else if (in_block) {
                // Build cleaned window (blank strings when gated).
                int has_open = (bsl > 0);
                if (has_open) {
                    has_open = 0;
                    for (size_t i = pos; i + bsl <= le; i++) {
                        if (memcmp(d + i, bs, bsl) == 0) {
                            has_open = 1;
                            break;
                        }
                    }
                }
                int need = 0;
                if (has_open) {
                    for (size_t i = pos; i < le && !need; i++) {
                        unsigned char c = d[i];
                        if (c == '"' || c == '\'' || c == '`') need = 1;
                    }
                } else {
                    for (size_t k = 0; k < nm && !need; k++) {
                        if (mlen[k] == 0) continue;
                        for (size_t i = pos; i + mlen[k] <= le; i++) {
                            if (memcmp(d + i, mbuf[k], mlen[k]) == 0) {
                                need = 1;
                                break;
                            }
                        }
                    }
                    if (need) {
                        need = 0;
                        for (size_t i = pos; i < le; i++) {
                            unsigned char c = d[i];
                            if (c == '"' || c == '\'' || c == '`') {
                                need = 1;
                                break;
                            }
                        }
                    }
                }
                const unsigned char *cb = d;
                size_t cs = pos, ce = le;
                if (need) {
                    size_t ln = le > pos ? le - pos : 0;
                    if (ln + 1 > scratch_cap) {
                        scratch_cap = ln + 1;
                        scratch = (unsigned char *)realloc(scratch, scratch_cap);
                    }
                    if (!scratch) break;
                    memcpy(scratch, d + pos, ln);
                    cl_blank_q(scratch, 0, ln, '"');
                    cl_blank_q(scratch, 0, ln, '`');
                    cl_blank_q(scratch, 0, ln, '\'');
                    cb = scratch;
                    cs = 0;
                    ce = ln;
                }
                if (isnested) {
                    int64_t si = 0, ei = 0;
                    if (bsl > 0) {
                        for (size_t i = cs; i + bsl <= ce; i++) {
                            if (memcmp(cb + i, bs, bsl) == 0) {
                                si++;
                                i += bsl - 1;
                            }
                        }
                    }
                    if (bel > 0) {
                        for (size_t i = cs; i + bel <= ce; i++) {
                            if (memcmp(cb + i, be, bel) == 0) {
                                ei++;
                                i += bel - 1;
                            }
                        }
                    }
                    depth += si - ei;
                    if (depth <= 0) {
                        in_block = 0;
                        depth = 0;
                    }
                } else if (bel > 0) {
                    int found = 0;
                    size_t last = 0;
                    for (size_t i = cs; i + bel <= ce; i++) {
                        if (memcmp(cb + i, be, bel) == 0) {
                            found = 1;
                            last = i;
                        }
                    }
                    if (found) {
                        in_block = 0;
                        size_t t = last + bel;
                        while (t < ce && cl_is_ws(cb[t])) t++;
                        if (t < ce) {
                            int tsw = 0;
                            for (size_t k = 0; k < nm && !tsw; k++) {
                                if (mlen[k] > 0 && the - tls >= mlen[k]) {
                                    // t-check runs on the RAW line,
                                    // bounded by the trimmed end (never
                                    // reads into the next line).
                                    size_t r = tls;
                                    if (r + mlen[k] <= the && memcmp(d + r, mbuf[k], mlen[k]) == 0) tsw = 1;
                                }
                            }
                            if (!tsw) {
                                code++;
                                goto nextline;
                            }
                        }
                    }
                }
                comments++;
            } else {
                int sw = 0;
                for (size_t k = 0; k < nm && !sw; k++) {
                    if (mlen[k] > 0 && the - tls >= mlen[k] && memcmp(d + tls, mbuf[k], mlen[k]) == 0) sw = 1;
                }
                if (sw) {
                    comments++;
                } else if (bsl > 0) {
                    int has = 0;
                    for (size_t i = pos; i + bsl <= le; i++) {
                        if (memcmp(d + i, bs, bsl) == 0) {
                            has = 1;
                            break;
                        }
                    }
                    if (!has) {
                        code++;
                    } else {
                        // Clean + classify (mirror of the in_block gate).
                        int need = 0;
                        for (size_t i = pos; i < le && !need; i++) {
                            unsigned char c = d[i];
                            if (c == '"' || c == '\'' || c == '`') need = 1;
                        }
                        const unsigned char *cb = d;
                        size_t cs = pos, ce = le;
                        if (need) {
                            size_t ln = le > pos ? le - pos : 0;
                            if (ln + 1 > scratch_cap) {
                                scratch_cap = ln + 1;
                                scratch = (unsigned char *)realloc(scratch, scratch_cap);
                            }
                            if (!scratch) break;
                            memcpy(scratch, d + pos, ln);
                            cl_blank_q(scratch, 0, ln, '"');
                            cl_blank_q(scratch, 0, ln, '`');
                            cl_blank_q(scratch, 0, ln, '\'');
                            cb = scratch;
                            cs = 0;
                            ce = ln;
                        }
                        int still = 0;
                        for (size_t i = cs; i + bsl <= ce; i++) {
                            if (memcmp(cb + i, bs, bsl) == 0) {
                                still = 1;
                                break;
                            }
                        }
                        if (!still) {
                            code++;
                        } else {
                            size_t bi = cs;
                            for (; bi + bsl <= ce; bi++) {
                                if (memcmp(cb + bi, bs, bsl) == 0) break;
                            }
                            size_t bl = cs;
                            while (bl < bi && cl_is_ws(cb[bl])) bl++;
                            size_t bh = bi;
                            while (bh > bl && cl_is_ws(cb[bh - 1])) bh--;
                            int commented = 0, commented_code = 0;
                            for (size_t k = 0; k < nm; k++) {
                                if (mlen[k] == 0) continue;
                                int fi = -1;
                                for (size_t i = bl; i + mlen[k] <= bh; i++) {
                                    if (memcmp(cb + i, mbuf[k], mlen[k]) == 0) {
                                        fi = (int)i;
                                        break;
                                    }
                                }
                                if (fi >= 0) {
                                    commented = 1;
                                    size_t st = (size_t)fi;
                                    while (st > bl && cl_is_ws(cb[st - 1])) st--;
                                    size_t ss = bl;
                                    while (ss < st && cl_is_ws(cb[ss])) ss++;
                                    if (ss < st) commented_code = 1;
                                }
                            }
                            if (commented) {
                                if (commented_code) code++;
                                else comments++;
                            } else if (bel > 0) {
                                int inl = 0;
                                for (size_t i = cs; i + bel <= ce; i++) {
                                    if (memcmp(cb + i, be, bel) == 0) {
                                        inl = 1;
                                        break;
                                    }
                                }
                                if (inl) {
                                    if (bl >= bh) comments++;
                                    else code++;
                                } else {
                                    in_block = 1;
                                    depth = 1;
                                    int tsw = 0;
                                    for (size_t k = 0; k < nm && !tsw; k++) {
                                        if (mlen[k] > 0 && the - tls >= mlen[k] && memcmp(d + tls, mbuf[k], mlen[k]) == 0)
                                            tsw = 1;
                                    }
                                    if (bl >= bh || tsw) comments++;
                                    else code++;
                                }
                            } else {
                                in_block = 1;
                                depth = 1;
                                int tsw = 0;
                                for (size_t k = 0; k < nm && !tsw; k++) {
                                    if (mlen[k] > 0 && the - tls >= mlen[k] && memcmp(d + tls, mbuf[k], mlen[k]) == 0)
                                        tsw = 1;
                                }
                                if (bl >= bh || tsw) comments++;
                                else code++;
                            }
                        }
                    }
                } else {
                    code++;
                }
            }
        nextline:
            if (le >= n) break;
            pos = le + 1;
        }
        free(scratch);
    }
done:
    zz_vec_append(arr, (zz_value){ZZ_INT, {.i = lines}}, &sub_err);
    zz_vec_append(arr, (zz_value){ZZ_INT, {.i = code}}, &sub_err);
    zz_vec_append(arr, (zz_value){ZZ_INT, {.i = comments}}, &sub_err);
    zz_vec_append(arr, (zz_value){ZZ_INT, {.i = blanks}}, &sub_err);
    return arr;
}

// str.trim_span(s, start, end) — trimmed [lo, hi] byte offsets. Unicode
// White_Space on both backends (explicit table, never the host trim).
zz_value zz_str_trim_span(zz_value s, zz_value start, zz_value end, int *err) {
    (void)err;
    zz_value arr = zz_array_new();
    int sub_err = 0;
    int64_t lo = 0, hi = 0;
    if (s.tag == ZZ_STR) {
        const unsigned char *d = (const unsigned char *)zz_str_ptr(s.s);
        size_t n = s.s->len;
        int64_t a = start.tag == ZZ_INT ? start.i : 0;
        int64_t b = end.tag == ZZ_INT ? end.i : 0;
        if (a < 0) a = 0;
        if ((uint64_t)a > n) a = (int64_t)n;
        if (b < 0) b = 0;
        if ((uint64_t)b > n) b = (int64_t)n;
        lo = a;
        hi = b > a ? b : a;
        size_t w;
        while ((size_t)lo < (size_t)hi && (w = ws_width_fwd(d, (size_t)lo, (size_t)hi)) != 0) lo += (int64_t)w;
        while (hi > lo && (w = ws_width_bwd(d, (size_t)lo, (size_t)hi)) != 0) hi -= (int64_t)w;
    }
    zz_vec_append(arr, (zz_value){ZZ_INT, {.i = lo}}, &sub_err);
    zz_vec_append(arr, (zz_value){ZZ_INT, {.i = hi}}, &sub_err);
    return arr;
}

// str.startswith(s, prefix)// str.startswith(s, prefix)
zz_value zz_str_startswith(zz_value s, zz_value prefix, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || prefix.tag != ZZ_STR) return (zz_value){ZZ_BOOL, {.b = false}};
    if (prefix.s->len > s.s->len) return (zz_value){ZZ_BOOL, {.b = false}};
    return (zz_value){ZZ_BOOL, {.b = memcmp(zz_str_ptr(s.s), zz_str_ptr(prefix.s), prefix.s->len) == 0}};
}

// str.endswith(s, suffix)
zz_value zz_str_endswith(zz_value s, zz_value suffix, int *err) {
    (void)err;
    if (s.tag != ZZ_STR || suffix.tag != ZZ_STR) return (zz_value){ZZ_BOOL, {.b = false}};
    if (suffix.s->len > s.s->len) return (zz_value){ZZ_BOOL, {.b = false}};
    return (zz_value){ZZ_BOOL, {.b = memcmp(zz_str_ptr(s.s) + s.s->len - suffix.s->len, zz_str_ptr(suffix.s), suffix.s->len) == 0}};
}

// str.trim(s) — strip leading/trailing whitespace (Unicode White_Space
// on both backends, matching the VM's `str::trim`, #277).
zz_value zz_str_trim(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) return s;
    const unsigned char *d = (const unsigned char *)zz_str_ptr(s.s);
    size_t len = s.s->len;
    size_t start = 0, end = len, w;
    while (start < end && (w = ws_width_fwd(d, start, end)) != 0) start += w;
    while (end > start && (w = ws_width_bwd(d, start, end)) != 0) end -= w;
    return zz_str_new((const char *)d + start, end - start);
}

// str.trim_start(s) — strip leading whitespace (Unicode, see trim).
zz_value zz_str_trim_start(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) return s;
    const unsigned char *d = (const unsigned char *)zz_str_ptr(s.s);
    size_t len = s.s->len;
    size_t start = 0, w;
    while (start < len && (w = ws_width_fwd(d, start, len)) != 0) start += w;
    return zz_str_new((const char *)d + start, len - start);
}

// str.trim_end(s) — strip trailing whitespace (Unicode, see trim).
zz_value zz_str_trim_end(zz_value s, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) return s;
    const unsigned char *d = (const unsigned char *)zz_str_ptr(s.s);
    size_t len = s.s->len;
    size_t end = len, w;
    while (end > 0 && (w = ws_width_bwd(d, 0, end)) != 0) end -= w;
    return zz_str_new((const char *)d, end);
}

// str.join(items, sep) — join array of strings with separator.
// Display semantics: non-string items stringify via display conversion
// (Options unwrap), matching the VM's `vec.join` / `str.join`.
zz_value zz_str_join(zz_value items, zz_value sep, int *err) {
    (void)err;
    // Fast path: flat string array from str.split — contiguous (ptr,len)
    // pairs, no per-item tag check or zz_str pointer chase.
    if (items.tag == ZZ_FLAT_STR_ARRAY) {
        zz_flat_str_array *f = items.flat_str;
        if (!f || f->len == 0) return zz_str_static("");
        const char *sep_d = "";
        size_t sep_len = 0;
        if (sep.tag == ZZ_STR) { sep_d = zz_str_ptr(sep.s); sep_len = sep.s->len; }
        size_t n = f->len;
        // Exact total length: pre-computed in split + separators.
        size_t total = f->total_len + sep_len * (n > 0 ? n - 1 : 0);
        char *buf = (char *)malloc(total + 1);
        if (!buf) return zz_str_static("");
        size_t pos = 0;
        // First item: no leading separator.
        memcpy(buf, f->pairs[0].ptr, f->pairs[0].len);
        pos = f->pairs[0].len;
        // Remaining items: separator + data, no branch in hot loop.
        for (size_t i = 1; i < n; i++) {
            if (sep_len == 1) buf[pos++] = sep_d[0];
            else { memcpy(buf + pos, sep_d, sep_len); pos += sep_len; }
            memcpy(buf + pos, f->pairs[i].ptr, f->pairs[i].len);
            pos += f->pairs[i].len;
        }
        buf[pos] = '\0';
        return zz_str_owned(buf);
    }
    if (items.tag != ZZ_ARRAY || !items.arr) return zz_str_static("");
    const char *sep_d = "";
    size_t sep_len = 0;
    if (sep.tag == ZZ_STR) { sep_d = zz_str_ptr(sep.s); sep_len = sep.s->len; }
    size_t n = items.arr->len;
    if (n == 0) return zz_str_static("");
    // Fast path: all items are ZZ_STR — single pass, no per-item overflow
    // check. Estimate 16 bytes/item + separators is always >= actual for
    // typical items; fallback handles mixed/longer items.
    size_t total_est = 16 * n + sep_len * (n - 1);
    char *buf = (char *)malloc(total_est + 1);
    if (!buf) return zz_str_static("");
    size_t pos = 0;
    // First item: no leading separator.
    if (n > 0) {
        zz_value v = items.arr->items[0];
        if (v.tag == ZZ_STR) {
            size_t l = v.s->len;
            if (__builtin_expect(pos + l > total_est, 0)) {
                size_t nc = total_est * 2;
                char *nb = (char *)realloc(buf, nc + 1);
                if (!nb) { free(buf); return zz_str_static(""); }
                buf = nb;
                total_est = nc;
            }
            memcpy(buf, zz_str_ptr(v.s), l);
            pos = l;
        } else {
            char *s = zz_value_to_display_string(&v);
            size_t l = strlen(s);
            if (__builtin_expect(pos + l > total_est, 0)) {
                size_t nc = total_est * 2;
                char *nb = (char *)realloc(buf, nc + 1);
                if (!nb) { free(s); free(buf); return zz_str_static(""); }
                buf = nb;
                total_est = nc;
            }
            memcpy(buf, s, l);
            pos = l;
            free(s);
        }
    }
    // Remaining items: separator + data, no `i > 0` branch in hot loop.
    for (size_t i = 1; i < n; i++) {
        if (sep_len == 1) buf[pos++] = sep_d[0];
        else { memcpy(buf + pos, sep_d, sep_len); pos += sep_len; }
        zz_value v = items.arr->items[i];
        // Prefetch next item's zz_str header to hide cache miss latency.
        if (i + 1 < n) {
            zz_value nv = items.arr->items[i + 1];
            if (nv.tag == ZZ_STR && nv.s) __builtin_prefetch(nv.s, 0, 3);
        }
        if (v.tag == ZZ_STR) {
            size_t l = v.s->len;
            if (__builtin_expect(pos + l > total_est, 0)) {
                size_t nc = total_est * 2;
                char *nb = (char *)realloc(buf, nc + 1);
                if (!nb) { free(buf); return zz_str_static(""); }
                buf = nb;
                total_est = nc;
            }
            memcpy(buf + pos, zz_str_ptr(v.s), l);
            pos += l;
        } else {
            char *s = zz_value_to_display_string(&v);
            size_t l = strlen(s);
            if (__builtin_expect(pos + l > total_est, 0)) {
                size_t nc = total_est * 2;
                char *nb = (char *)realloc(buf, nc + 1);
                if (!nb) { free(s); free(buf); return zz_str_static(""); }
                buf = nb;
                total_est = nc;
            }
            memcpy(buf + pos, s, l);
            pos += l;
            free(s);
        }
    }
    buf[pos] = '\0';
    return zz_str_owned(buf);
}

// str.split(s, sep) — split string by separator
// Returns a ZZ_FLAT_STR_ARRAY: contiguous (ptr,len) pairs table with
// zero-copy parts referencing the original string buffer. No per-part
// header allocation — the pairs table is a single malloc.
zz_value zz_str_split(zz_value s, zz_value sep, int *err) {
    (void)err;
    if (s.tag != ZZ_STR) {
        zz_flat_str_array *f = (zz_flat_str_array *)calloc(1, sizeof(zz_flat_str_array));
        if (!f) return zz_array_new();
        f->refs = 1;
        return (zz_value){ZZ_FLAT_STR_ARRAY, {.flat_str = f}};
    }
    const char *d = zz_str_ptr(s.s);
    size_t len = s.s->len;
    const char *sd = ""; size_t slen = 0;
    if (sep.tag == ZZ_STR) { sd = zz_str_ptr(sep.s); slen = sep.s->len; }
    // Count separators first so we can pre-size the pairs table and avoid
    // realloc cascade.
    size_t approx_count = 1;
    if (slen > 0) {
        const char *p = d;
        while ((p = (const char *)memchr(p, sd[0], len - (p - d))) != NULL) {
            approx_count++;
            p += slen;
        }
    } else {
        // Empty separator: leading "" + one item per scalar + trailing "".
        // At most one scalar per byte, so `len + 2` is a safe upper bound.
        approx_count = len + 2;
    }
    zz_flat_str_array *f = (zz_flat_str_array *)calloc(1, sizeof(zz_flat_str_array));
    if (!f) return zz_array_new();
    f->refs = 1;
    f->len = approx_count;
    f->pairs = (zz_flat_str_pair *)calloc(approx_count, sizeof(zz_flat_str_pair));
    if (!f->pairs) { free(f); return zz_array_new(); }
    size_t n = 0;
    if (slen == 0) {
        // Empty separator: leading "" + one item per char (Unicode scalar
        // values, like the VM) + trailing "" — matches Rust `split("")`
        // exactly (`"ab"` → `["", "a", "b", ""]`, `""` → `["", ""]`).
        f->pairs[n].ptr = d; f->pairs[n].len = 0; n++;
        size_t i = 0;
        while (i < len) {
            size_t l = zz_utf8_seq_len((const unsigned char *)(d + i), len - i);
            f->pairs[n].ptr = d + i; f->pairs[n].len = l; n++;
            i += l;
        }
        f->pairs[n].ptr = d + len; f->pairs[n].len = 0; n++;
        f->len = n;
        return (zz_value){ZZ_FLAT_STR_ARRAY, {.flat_str = f}};
    }
    size_t pos = 0;
    for (;;) {
        const char *sep_pos = NULL;
        if (slen > 0 && pos < len) {
            if (slen == 1) {
                // Unrolled byte scan for single-char separator: processes
                // 8 bytes per loop iteration, reducing branch overhead
                // for short runs (~11 bytes per part).
                const char *p = d + pos;
                const char *end = d + len;
                while (p + 7 < end) {
                    if (p[0] == sd[0]) break;
                    if (p[1] == sd[0]) { p++; break; }
                    if (p[2] == sd[0]) { p += 2; break; }
                    if (p[3] == sd[0]) { p += 3; break; }
                    if (p[4] == sd[0]) { p += 4; break; }
                    if (p[5] == sd[0]) { p += 5; break; }
                    if (p[6] == sd[0]) { p += 6; break; }
                    if (p[7] == sd[0]) { p += 7; break; }
                    p += 8;
                }
                while (p < end && *p != sd[0]) p++;
                if (p < end) sep_pos = p;
            } else {
                sep_pos = (const char *)memchr(d + pos, sd[0], len - pos);
                if (sep_pos && slen > 1) {
                    size_t remaining = len - (size_t)(sep_pos - d);
                    if (remaining < slen || memcmp(sep_pos, sd, slen) != 0) {
                        pos = (size_t)(sep_pos - d) + 1;
                        continue;
                    }
                }
            }
        }

        size_t part_start = pos;
        size_t part_len;
        int done;
        if (sep_pos) {
            part_len = (size_t)(sep_pos - (d + pos));
            pos = (size_t)(sep_pos - d) + slen;
            done = 0;
        } else {
            part_len = len - pos;
            pos = len;
            done = 1;
        }

        // Zero-copy: part references into original buffer (s outlives parts
        // at all split call sites). No per-part header allocation — just
        // store (ptr, len) in the pairs table.
        f->pairs[n].ptr = d + part_start;
        f->pairs[n].len = part_len;
        f->total_len += part_len;
        n++;

        if (done) break;
    }
    f->len = n;
    return (zz_value){ZZ_FLAT_STR_ARRAY, {.flat_str = f}};
}

// Fast int64 → decimal (P7): two-digit lookup table writes pairs per
// division, halving (expensive) divisions vs one-digit loops and skipping
// snprintf's format/varargs/locale machinery entirely. Writes backwards
// from `end` (one past the buffer); buffer needs >= 22 bytes (20 digits
// + sign + slack). Returns pointer to the first char; length via *len.
static const char *zz_fmt_i64(char *end, int64_t n, size_t *len) {
    static const char pairs[] =
        "00010203040506070809"
        "10111213141516171819"
        "20212223242526272829"
        "30313233343536373839"
        "40414243444546474849"
        "50515253545556575859"
        "60616263646566676869"
        "70717273747576777879"
        "80818283848586878889"
        "90919293949596979899";
    uint64_t u;
    int neg = 0;
    if (n < 0) {
        neg = 1;
        u = 0u - (uint64_t)n;  // exact even for INT64_MIN
    } else {
        u = (uint64_t)n;
    }
    char *p = end;
    while (u >= 100) {
        unsigned r = (unsigned)(u % 100);
        u /= 100;
        *--p = pairs[r * 2 + 1];
        *--p = pairs[r * 2];
    }
    // Final 1–2 digits: never emit a leading zero.
    unsigned last = (unsigned)u;
    *--p = pairs[last * 2 + 1];
    if (last >= 10) {
        *--p = pairs[last * 2];
    }
    if (neg) {
        *--p = '-';
    }
    *len = (size_t)(end - p);
    return p;
}

// Fast int → string: format into a 24-byte stack buffer, then SSO.
// Avoids the zz_value_to_string strbuf path (malloc 256 + free) for the
// most common cast in loops (`str(i)`). int64 min is 20 chars, always SSO.
zz_value zz_str_from_int(int64_t n) {
    char buf[24];
    size_t len;
    const char *p = zz_fmt_i64(buf + sizeof buf, n, &len);
    return zz_str_new(p, len);
}

// Append a formatted int directly into the string buffer: one grow +
// memcpy, no zz_value temp, no arena staging, no release. Used by the
// `s = s + ... + str(i) + ...` append-chain fast path.
void zz_str_append_int(zz_value *a, int64_t n) {
    char buf[24];
    size_t len;
    const char *p = zz_fmt_i64(buf + sizeof buf, n, &len);
    zz_str_append_lit(a, p, len);
}

// Append a bool in display form (`true`/`false`, matching
// zz_print_value_display and the VM).
void zz_str_append_bool(zz_value *a, bool b) {
    if (b) zz_str_append_lit(a, "true", 4);
    else zz_str_append_lit(a, "false", 5);
}

// Append a double canonically into the string buffer: one grow + memcpy,
// no zz_value temp, no arena staging, no release. Used by the
// `s = s + ... + str(f)` append-chain fast path. Matches
// `zz_to_str(zz_float(x))` byte for byte.
void zz_str_append_double(zz_value *a, double x) {
    char stack[ZZ_FLOAT_STACK];
    char *heap = NULL;
    size_t n = 0;
    const char *s = zz_canonical_double(x, stack, &heap, &n);
    zz_str_append_lit(a, s, n);
    free(heap);
}

// typeof(v) — return type name as string.
// zz_str(v) — cast to string (display semantics: unwraps Option).
zz_value zz_str_cast(zz_value v, int *err) {
    (void)err;
    if (v.tag == ZZ_INT) return zz_str_from_int(v.i);
    char *s = zz_value_to_display_string(&v);
    return zz_str_owned(s);
}

// Arena-aware str cast: converts v to string and allocates the result on
// the arena (refs=0 sentinel). The intermediate char* from display
// conversion is freed after copying to the arena.
zz_value zz_str_cast_arena(zz_value v, int *err, zz_arena *arena) {
    (void)err;
    if (!arena) return zz_str_cast(v, err);
    // Int fast path: LUT-format, then arena-allocate (SSO, zero heap).
    // Skips the zz_value_to_string strbuf malloc/free entirely.
    if (v.tag == ZZ_INT) {
        char ibuf[24];
        size_t ilen;
        const char *p = zz_fmt_i64(ibuf + sizeof ibuf, v.i, &ilen);
        return zz_str_new_arena(p, ilen, arena);
    }
    char *s = zz_value_to_display_string(&v);
    size_t len = strlen(s);
    zz_str *str = (zz_str *)zz_arena_alloc(arena, sizeof(zz_str), 8);
    str->refs = 0;
    str->interned = 0;
    str->len = len;
    if (len <= ZZ_SSO_MAX) {
        str->cap = 0;
        memcpy(str->sso, s, len);
        str->sso[len] = '\0';
    } else {
        str->cap = len;
        str->heap = (char *)zz_arena_alloc(arena, len + 1, 1);
        memcpy(str->heap, s, len);
        str->heap[len] = '\0';
    }
    free(s);
    zz_value rv;
    rv.tag = ZZ_STR;
    rv.s = str;
    return rv;
}

// to_str(v) — convert any value to a string zz_value (for fstring interpolation).
// Display semantics: auto-unwraps Option; only `zz_dbg` / `:?` keep wrappers.
zz_value zz_to_str(zz_value v, int *err) {
    (void)err;
    char *s = zz_value_to_display_string(&v);
    return zz_str_owned(s);
}
