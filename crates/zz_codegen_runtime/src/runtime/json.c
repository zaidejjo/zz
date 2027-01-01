// ZZ native runtime — native JSON parsing, stringifying, and utilities.
//
// Parses recursive JSON into plain zz_values matching the VM grammar
// and serializes zz_values back to compact JSON text.
#include "runtime.h"

#include <math.h>

// `zz_float_format_raw` is provided by libzz_native_rt. The reference is
// weak: libzz_rt.a is linked for every AOT program (it is a single TU that
// also pulls json.c), so a strong reference here would force every binary
// to link `libzz_native_rt.a` even when no float is ever formatted. When
// `ZZ_LINK_FLOAT == 0` the symbol is not provided and the call sites below
// trap with a clear error instead of calling NULL.
#ifndef ZZ_LINK_FLOAT
#define ZZ_LINK_FLOAT 1
#endif
#if ZZ_LINK_FLOAT
#if defined(__APPLE__)
#define ZZ_JSON_WEAK_FLOAT __attribute__((weak_import))
#elif defined(ZZ_OS_WINDOWS)
// MSVC/link.exe has no weak symbols: reference strongly. libzz_native_rt.lib
// is linked whenever floats are reachable (float_link), so the symbol
// resolves for every program that can format a float.
#define ZZ_JSON_WEAK_FLOAT 
#else
#define ZZ_JSON_WEAK_FLOAT __attribute__((weak))
#endif
size_t zz_float_format_raw(double x, char *buf, size_t cap) ZZ_JSON_WEAK_FLOAT;
#endif

// Format a float for JSON output, mirroring `zz_canonical_double`'s
// fail-closed trap when the Rust core is unavailable. json.c formats
// integral floats (< 1e15) itself via snprintf and only reaches this helper
// for non-integral / large floats.
#if ZZ_LINK_FLOAT
static size_t json_format_float(double x, char *buf, size_t cap) {
    if (!zz_float_format_raw) {
        fprintf(stderr,
                "zz error: float formatting needs the Rust core "
                "(JSON value contains a float but libzz_native_rt is not "
                "linked; rebuild without --static)\n");
        exit(1);
    }
    return zz_float_format_raw(x, buf, cap);
}
#else
static size_t json_format_float(double x, char *buf, size_t cap) {
    (void)x;
    (void)buf;
    (void)cap;
    fprintf(stderr,
            "zz error: float formatting needs the Rust core "
            "(JSON value contains a float but libzz_native_rt is not "
            "linked; rebuild without --static)\n");
    exit(1);
}
#endif

// Wrap a raw value as a JSON value (mirrors the VM's `Value::Json`).
// The payload is a reference-counted box on the same path as
// Option/Result variants (see `zz_vbox`).
zz_value zz_json_wrap(zz_value inner) {
    return (zz_value){ZZ_JSON, {.payload = zz_vbox_new(inner)}};
}

// Unwrap a ZZ_JSON payload (or pass through plain values).
zz_value zz_json_unwrap(zz_value v) {
    return (v.tag == ZZ_JSON && v.payload) ? *v.payload : v;
}

// "invalid JSON: {parser error}" — malloc'd, for zz_str_owned.
static char *text_invalid_json(const char *inner) {
    size_t il = strlen(inner);
    static const char prefix[] = "invalid JSON: ";
    size_t pl = sizeof(prefix) - 1;
    if (il > SIZE_MAX - pl - 1) {
        fprintf(stderr, "zz error: JSON error message overflow\n");
        exit(1);
    }
    char *out = (char *)malloc(pl + il + 1);
    memcpy(out, prefix, pl);
    memcpy(out + pl, inner, il);
    out[pl + il] = '\0';
    return out;
}

// ---- JSON parser (matches the VM's grammar + error messages) ------------
// Parse recursive JSON into plain zz_values: unit=null, bool, int/float,
// str, array, dict (string keys, insertion order preserved).
typedef struct {
    const char *s;
    size_t len;
    size_t pos;
    char err[160];
} json_parser;

static void json_err(json_parser *p, const char *fmt, int a, int b) {
    (void)fmt;
    // Build via snprintf into p->err with up to two int args (pos/size).
    snprintf(p->err, sizeof(p->err), fmt, a, b);
}

// Convert byte position to 1-based line and column.
static void json_line_col(json_parser *p, size_t pos, int *line, int *col) {
    int l = 1, c = 1;
    for (size_t i = 0; i < pos && i < p->len; i++) {
        if (p->s[i] == '\n') { l++; c = 1; } else { c++; }
    }
    *line = l; *col = c;
}

static char json_peek(json_parser *p) {
    return p->pos < p->len ? p->s[p->pos] : '\0';
}

static void json_skip_ws(json_parser *p) {
    while (p->pos < p->len) {
        char c = p->s[p->pos];
        if (c == ' ' || c == '\t' || c == '\n' || c == '\r') p->pos++;
        else break;
    }
}

static int json_eat(json_parser *p, char c) {
    if (p->pos < p->len && p->s[p->pos] == c) { p->pos++; return 1; }
    return 0;
}

static int json_parse_value(json_parser *p, zz_value *out);

static int json_parse_str(json_parser *p, zz_value *out) {
    if (!json_eat(p, '"')) {
        int line, col; json_line_col(p, p->pos, &line, &col);
        snprintf(p->err, sizeof(p->err), "expected `\"` at line %d, col %d", line, col);
        return -1;
    }
    // First pass: measure decoded size.
    size_t cap = 0;
    size_t q = p->pos;
    while (q < p->len && p->s[q] != '"') {
        if (p->s[q] == '\\') {
            if (q + 1 >= p->len) { snprintf(p->err, sizeof(p->err), "unterminated string"); return -1; }
            q += 2;
        } else {
            q++;
        }
        cap++;
    }
    if (q >= p->len) { snprintf(p->err, sizeof(p->err), "unterminated string"); return -1; }
    zz_str *str = str_alloc(cap);
    char *sd = zz_str_ptr(str);
    size_t w = 0;
    while (p->pos < p->len && p->s[p->pos] != '"') {
        char c = p->s[p->pos];
        if (c == '\\') {
            p->pos++;
            char e = p->s[p->pos];
            switch (e) {
                case '"': sd[w++] = '"'; break;
                case '\\': sd[w++] = '\\'; break;
                case '/': sd[w++] = '/'; break;
                case 'b': sd[w++] = '\b'; break;
                case 'f': sd[w++] = '\f'; break;
                case 'n': sd[w++] = '\n'; break;
                case 'r': sd[w++] = '\r'; break;
                case 't': sd[w++] = '\t'; break;
                case 'u': {
                    p->pos++;
                    if (p->pos + 4 > p->len) { snprintf(p->err, sizeof(p->err), "truncated \\u escape"); goto fail; }
                    unsigned code = 0;
                    for (int i = 0; i < 4; i++) {
                        char h = p->s[p->pos + i];
                        code <<= 4;
                        if (h >= '0' && h <= '9') code |= (h - '0');
                        else if (h >= 'a' && h <= 'f') code |= (h - 'a' + 10);
                        else if (h >= 'A' && h <= 'F') code |= (h - 'A' + 10);
                        else { int line, col; json_line_col(p, p->pos, &line, &col); snprintf(p->err, sizeof(p->err), "invalid \\u escape at line %d, col %d", line, col); goto fail; }
                    }
                    p->pos += 4;
                    if (code < 0x80) sd[w++] = (char)code;
                    else if (code < 0x800) {
                        sd[w++] = (char)(0xC0 | (code >> 6));
                        sd[w++] = (char)(0x80 | (code & 0x3F));
                    } else {
                        sd[w++] = (char)(0xE0 | (code >> 12));
                        sd[w++] = (char)(0x80 | ((code >> 6) & 0x3F));
                        sd[w++] = (char)(0x80 | (code & 0x3F));
                    }
                    break;
                }
                default:
                    { int line, col; json_line_col(p, p->pos, &line, &col); snprintf(p->err, sizeof(p->err), "invalid escape `\\%c` at line %d, col %d", e, line, col); }
                    goto fail;
            }
            p->pos++;
        } else {
            sd[w++] = c;
            p->pos++;
        }
    }
    sd[w] = '\0';
    str->len = w;
    if (!json_eat(p, '"')) { snprintf(p->err, sizeof(p->err), "unterminated string"); goto fail; }
    // Shrink unused capacity warning-free: leave cap as is.
    *out = (zz_value){ZZ_STR, {.s = str}};
    return 0;
fail:
    // str_alloc always committed a header (heap or SSO). Free the heap
    // buffer when one was allocated, then recycle the header. Without this
    // every malformed JSON string leaks its heap payload.
    if (str->cap > 0) free(str->heap);
    zz_str_header_free(str);
    return -1;
}

static int json_parse_number(json_parser *p, zz_value *out) {
    size_t start = p->pos;
    json_eat(p, '-');
    while (p->pos < p->len && p->s[p->pos] >= '0' && p->s[p->pos] <= '9') p->pos++;
    if (p->pos < p->len && p->s[p->pos] == '.') {
        p->pos++;
        while (p->pos < p->len && p->s[p->pos] >= '0' && p->s[p->pos] <= '9') p->pos++;
    }
    if (p->pos < p->len && (p->s[p->pos] == 'e' || p->s[p->pos] == 'E')) {
        p->pos++;
        if (p->pos < p->len && (p->s[p->pos] == '+' || p->s[p->pos] == '-')) p->pos++;
        while (p->pos < p->len && p->s[p->pos] >= '0' && p->s[p->pos] <= '9') p->pos++;
    }
    if (p->pos == start) {
        snprintf(p->err, sizeof(p->err), "invalid number");
        return -1;
    }
    // strtod scans until a non-digit/NUL, but the source buffer is not
    // NUL-terminated: a number ending exactly at p->len would make strtod
    // read past the input (B12). Copy the scanned digits to a NUL-terminated
    // buffer first (stack for typical sizes, heap for very long numbers).
    size_t n = p->pos - start;
    char num[64];
    char *numbuf = num;
    if (n > sizeof(num) - 1) {
        numbuf = (char *)malloc(n + 1);
        if (!numbuf) { snprintf(p->err, sizeof(p->err), "out of memory"); return -1; }
    }
    memcpy(numbuf, p->s + start, n);
    numbuf[n] = '\0';
    char *endptr;
    double d = strtod(numbuf, &endptr);
    if (endptr != numbuf + n) {
        if (numbuf != num) free(numbuf);
        snprintf(p->err, sizeof(p->err), "invalid number");
        return -1;
    }
    if (numbuf != num) free(numbuf);
    *out = (zz_value){ZZ_FLOAT, {.f = d}};
    return 0;
}

static int json_parse_value(json_parser *p, zz_value *out) {
    json_skip_ws(p);
    char c = json_peek(p);
    if (c == '\0') {
        snprintf(p->err, sizeof(p->err), "unexpected end of input");
        return -1;
    }
    if (c == 'n') {
        if (p->pos + 4 <= p->len && memcmp(p->s + p->pos, "null", 4) == 0) { p->pos += 4; *out = zz_unit(); return 0; }
        int line, col; json_line_col(p, p->pos, &line, &col);
        snprintf(p->err, sizeof(p->err), "invalid literal at line %d, col %d", line, col);
        return -1;
    }
    if (c == 't') {
        if (p->pos + 4 <= p->len && memcmp(p->s + p->pos, "true", 4) == 0) { p->pos += 4; *out = (zz_value){ZZ_BOOL, {.b = true}}; return 0; }
        int line, col; json_line_col(p, p->pos, &line, &col);
        snprintf(p->err, sizeof(p->err), "invalid literal at line %d, col %d", line, col);
        return -1;
    }
    if (c == 'f') {
        if (p->pos + 5 <= p->len && memcmp(p->s + p->pos, "false", 5) == 0) { p->pos += 5; *out = (zz_value){ZZ_BOOL, {.b = false}}; return 0; }
        int line, col; json_line_col(p, p->pos, &line, &col);
        snprintf(p->err, sizeof(p->err), "invalid literal at line %d, col %d", line, col);
        return -1;
    }
    if (c == '"') return json_parse_str(p, out);
    if (c == '[') {
        p->pos++;
        zz_value arr = zz_array_new();
        json_skip_ws(p);
        if (json_eat(p, ']')) { *out = arr; return 0; }
        for (;;) {
            json_skip_ws(p);
            zz_value item;
            if (json_parse_value(p, &item) != 0) { zz_release(&arr); return -1; }
            zz_array_push(arr.arr, item);
            json_skip_ws(p);
            if (json_eat(p, ',')) continue;
            if (json_eat(p, ']')) { *out = arr; return 0; }
            { int line, col; json_line_col(p, p->pos, &line, &col);
            snprintf(p->err, sizeof(p->err), "expected `]` at line %d, col %d", line, col); }
            zz_release(&arr);
            return -1;
        }
    }
    if (c == '{') {
        p->pos++;
        zz_value dict = zz_dict_new();
        json_skip_ws(p);
        if (json_eat(p, '}')) { *out = dict; return 0; }
        for (;;) {
            json_skip_ws(p);
            zz_value k;
            if (json_parse_str(p, &k) != 0) { zz_release(&dict); return -1; }
            json_skip_ws(p);
            if (!json_eat(p, ':')) {
                int line, col; json_line_col(p, p->pos, &line, &col);
                snprintf(p->err, sizeof(p->err), "expected `:` at line %d, col %d", line, col);
                zz_release(&k); zz_release(&dict);
                return -1;
            }
            json_skip_ws(p);
            zz_value v;
            if (json_parse_value(p, &v) != 0) { zz_release(&k); zz_release(&dict); return -1; }
            zz_dict_set(dict.dict, k, v);
            zz_release(&k);
            json_skip_ws(p);
            if (json_eat(p, ',')) continue;
            if (json_eat(p, '}')) { *out = dict; return 0; }
            { int line, col; json_line_col(p, p->pos, &line, &col);
            snprintf(p->err, sizeof(p->err), "expected `}` at line %d, col %d", line, col); }
            zz_release(&dict);
            return -1;
        }
    }
    if (c == '-' || (c >= '0' && c <= '9')) return json_parse_number(p, out);
    { int line, col; json_line_col(p, p->pos, &line, &col);
    snprintf(p->err, sizeof(p->err), "unexpected character `%c` at line %d, col %d", c, line, col); }
    return -1;
}

// json.parse(s) → Result(Ok(Json)) / Result(Err("invalid JSON: ..."))
zz_value zz_json_parse(zz_value s, int *err) {
    if (s.tag != ZZ_STR) { *err = 1; return zz_unit(); }
    json_parser p = { .s = zz_str_cptr(s.s), .len = s.s->len, .pos = 0, .err = {0} };
    zz_value raw;
    if (json_parse_value(&p, &raw) != 0) {
        return zz_variant_err(zz_str_owned(text_invalid_json(p.err)));
    }
    json_skip_ws(&p);
    if (p.pos < p.len) {
        int line, col; json_line_col(&p, p.pos, &line, &col);
        snprintf(p.err, sizeof(p.err), "unexpected trailing characters at line %d, col %d", line, col);
        return zz_variant_err(zz_str_owned(text_invalid_json(p.err)));
    }
    return zz_variant_ok(zz_json_wrap(raw));
}

// ---- compact JSON serializer (matches VM to_json_string) -----------------
static void json_append_str_sb(SB *sb, const char *s, size_t len);
// Append a dict key as a JSON object key. String keys take the fast path;
// other key types are serialized by their display form (see the helper).
static void json_append_key(SB *sb, zz_value key);
void json_serialize(SB *sb, zz_value v) {
    v = zz_json_unwrap(v);
    switch (v.tag) {
    case ZZ_UNIT:
        sb_str(sb, "null", 4);
        break;
    case ZZ_BOOL:
        sb_str(sb, v.b ? "true" : "false", v.b ? 4 : 5);
        break;
    case ZZ_INT:
        { char buf[32]; int n = snprintf(buf, sizeof buf, "%lld", (long long)v.i); sb_str(sb, buf, (size_t)n); }
        break;
    case ZZ_FLOAT: {
        // Match the VM's `format_number` (json.rs): integral floats < 1e15
        // render without a decimal point (`1`, not `1.0`).
        char stack[ZZ_FLOAT_STACK];
        char *heap = NULL;
        size_t n = 0;
        const char *s;
        if (isfinite(v.f) && floor(v.f) == v.f && fabs(v.f) < 1e15) {
            n = snprintf(stack, sizeof stack, "%.0f", v.f);
            s = stack;
        } else {
            n = json_format_float(v.f, stack, sizeof stack);
            s = stack;
        }
        if (n >= sizeof stack) {
            heap = (char *)malloc(n + 1);
            if (!heap) {
                fprintf(stderr, "zz: out of memory (float formatting)\n");
                exit(1);
            }
            n = json_format_float(v.f, heap, n + 1);
            s = heap;
        }
        sb_str(sb, s, n);
        free(heap);
        break;
    }
    case ZZ_STR: {
        sb_str(sb, "\"", 1);
        json_append_str_sb(sb, zz_str_cptr(v.s), v.s->len);
        sb_str(sb, "\"", 1);
        break;
    }
    case ZZ_ARRAY: {
        sb_str(sb, "[", 1);
        for (size_t i = 0; i < v.arr->len; i++) {
            if (i > 0) sb_str(sb, ",", 1);
            json_serialize(sb, v.arr->items[i]);
        }
        sb_str(sb, "]", 1);
        break;
    }
    case ZZ_BYTES: {
        // Same as an int array (matches the VM).
        sb_str(sb, "[", 1);
        if (v.bytes && v.bytes->buf) {
            for (size_t i = 0; i < v.bytes->len; i++) {
                if (i > 0) sb_str(sb, ",", 1);
                char num[4];
                snprintf(num, sizeof num, "%u",
                         v.bytes->buf->data[v.bytes->off + i]);
                sb_str(sb, num, strlen(num));
            }
        }
        sb_str(sb, "]", 1);
        break;
    }
    case ZZ_DICT: {
        sb_str(sb, "{", 1);
        for (size_t i = 0; i < v.dict->len; i++) {
            if (i > 0) sb_str(sb, ",", 1);
            zz_dict_entry *e = &v.dict->entries[i];
            sb_str(sb, "\"", 1);
            json_append_key(sb, e->key);
            sb_str(sb, "\":", 2);
            json_serialize(sb, e->val);
        }
        sb_str(sb, "}", 1);
        break;
    }
    case ZZ_OBJECT: {
        // Serialize a struct instance as a JSON object: field name →
        // serialized field value. Mirrors the VM's `value_to_json` in
        // zz_stdlib/src/natives/json/mod.rs.
        if (!v.obj || v.obj->len == 0) { sb_str(sb, "{}", 2); break; }
        sb_str(sb, "{", 1);
        for (size_t i = 0; i < v.obj->len; i++) {
            if (i > 0) sb_str(sb, ",", 1);
            zz_value key = v.obj->fields[2 * i];
            zz_value val = v.obj->fields[2 * i + 1];
            sb_str(sb, "\"", 1);
            json_append_key(sb, key);
            sb_str(sb, "\":", 2);
            json_serialize(sb, val);
        }
        sb_str(sb, "}", 1);
        break;
    }
    case ZZ_OPTION_SOME:
    case ZZ_OPTION_NONE:
    case ZZ_RESULT_OK:
    case ZZ_RESULT_ERR:
        json_serialize(sb, (v.payload ? *v.payload : zz_unit()));
        break;
    default:
        sb_str(sb, "null", 4);
        break;
    }
}

static void json_append_str_sb(SB *sb, const char *s, size_t len) {
    for (size_t i = 0; i < len; i++) {
        char c = s[i];
        switch (c) {
        case '"': sb_str(sb, "\\\"", 2); break;
        case '\\': sb_str(sb, "\\\\", 2); break;
        case '\n': sb_str(sb, "\\n", 2); break;
        case '\r': sb_str(sb, "\\r", 2); break;
        case '\t': sb_str(sb, "\\t", 2); break;
        default:
            if ((unsigned char)c < 0x20) {
                char buf[8]; int n = snprintf(buf, sizeof buf, "\\u%04x", (unsigned)c);
                sb_str(sb, buf, (size_t)n);
            } else {
                sb_str(sb, s + i, 1);
            }
            break;
        }
    }
}

// A dict key rendered as a JSON object key. String keys are the common case
// and take the escaping fast path; any other key type is rendered by its
// display form (`1` → "1"). `std.json.stringify` rejects non-string keys
// before it gets here (VM parity); the lenient path exists for `json_to_cstr`
// (HTTP bodies), which has no error channel.
static void json_append_key(SB *sb, zz_value key) {
    if (key.tag == ZZ_STR && key.s) {
        json_append_str_sb(sb, zz_str_cptr(key.s), key.s->len);
        return;
    }
    char *txt = zz_value_to_display_string(&key);
    if (!txt) return;
    json_append_str_sb(sb, txt, strlen(txt));
    free(txt);
}

// First non-string dict key reachable from `v`. The VM's `stringify` refuses
// such values ("cannot serialize a non-string key") rather than inventing a
// spelling, so mirror that before serializing.
static int json_find_nonstr_key(zz_value v, zz_value *bad, int depth) {
    if (depth > 64) return 0;
    v = zz_json_unwrap(v);
    switch (v.tag) {
    case ZZ_DICT:
        if (!v.dict) return 0;
        for (size_t i = 0; i < v.dict->len; i++) {
            if (v.dict->entries[i].key.tag != ZZ_STR) {
                *bad = v.dict->entries[i].key;
                return 1;
            }
            if (json_find_nonstr_key(v.dict->entries[i].val, bad, depth + 1))
                return 1;
        }
        return 0;
    case ZZ_ARRAY:
    case ZZ_TUPLE:
        if (!v.arr) return 0;
        for (size_t i = 0; i < v.arr->len; i++) {
            if (json_find_nonstr_key(v.arr->items[i], bad, depth + 1))
                return 1;
        }
        return 0;
    case ZZ_OPTION_SOME:
    case ZZ_RESULT_OK:
    case ZZ_RESULT_ERR:
    case ZZ_JSON:
        return v.payload ? json_find_nonstr_key(*v.payload, bad, depth + 1) : 0;
    default:
        return 0;
    }
}

// json.stringify(v) → Result(Ok(compact json str))
zz_value zz_json_stringify(zz_value v, int *err) {
    (void)err;
    zz_value bad = zz_unit();
    if (json_find_nonstr_key(v, &bad, 0)) {
        char buf[256];
        char *txt = zz_value_to_display_string(&bad);
        snprintf(buf, sizeof buf,
                 "std.json.stringify: cannot serialize a non-string key (`%s`)",
                 txt ? txt : "?");
        free(txt);
        return zz_variant_err(zz_str_owned(copy_cstr(buf, strlen(buf))));
    }
    SB sb = {0};
    json_serialize(&sb, v);
    zz_value out = zz_str_owned(sb_take(&sb));
    return zz_variant_ok(out);
}

// Compact JSON text of a value (malloc'd). Unwraps ZZ_JSON payloads.
char *json_to_cstr(zz_value v) {
    SB sb = {0};
    json_serialize(&sb, v);
    return sb_take(&sb);
}

// json.get(j, key) → Result(Ok(Json)) / Result(Err(msg))
zz_value zz_json_get(zz_value j, zz_value key, int *err) {
    (void)err;
    zz_value inner = zz_json_unwrap(j);
    if (key.tag != ZZ_STR) return zz_variant_err(zz_str_static("expected a string key"));
    const zz_str *k = key.s;
    switch (inner.tag) {
    case ZZ_DICT: {
        size_t pos;
        if (zz_dict_find(inner.dict, key, &pos)) {
            return zz_variant_ok(zz_json_wrap(zz_clone(inner.dict->entries[pos].val)));
        }
        char buf[160];
        int n = snprintf(buf, sizeof buf, "key `%s` not found", zz_str_cptr(k));
        return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
    }
    case ZZ_ARRAY: {
        char *endptr;
        long idx = strtol(zz_str_cptr(k), &endptr, 10);
        if (endptr != zz_str_cptr(k) + k->len) {
            char buf[192];
            int n = snprintf(buf, sizeof buf, "expected a numeric index for array, got `%s`", zz_str_cptr(k));
            return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
        }
        if (idx < 0 || (size_t)idx >= inner.arr->len) {
            char buf[160];
            int n = snprintf(buf, sizeof buf, "index %ld out of bounds (len %zu)", idx, inner.arr->len);
            return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
        }
        return zz_variant_ok(zz_json_wrap(zz_clone(inner.arr->items[(size_t)idx])));
    }
    default: {
        // Best-effort description of the scalar for the error (VM displays
        // the JSON value itself; exact text only matters for fixtures that
        // hit this branch, which currently do not).
        char buf[200];
        int n = 0;
        if (inner.tag == ZZ_STR) {
            n = snprintf(buf, sizeof buf, "\"%.*s\"", (int)inner.s->len, zz_str_cptr(inner.s));
        } else if (inner.tag == ZZ_INT) {
            n = snprintf(buf, sizeof buf, "%lld", (long long)inner.i);
        } else if (inner.tag == ZZ_FLOAT) {
            n = snprintf(buf, sizeof buf, "%.15g", inner.f);
        } else if (inner.tag == ZZ_BOOL) {
            n = snprintf(buf, sizeof buf, "%s", inner.b ? "true" : "false");
        } else {
            n = snprintf(buf, sizeof buf, "null");
        }
        char msg[240];
        int m = snprintf(msg, sizeof msg, "expected an object or array, found `%.*s`", n, buf);
        return zz_variant_err(zz_str_owned(copy_cstr(msg, (size_t)m)));
    }
    }
}

// json.as_str/int/float/bool — unwrap the payload to a plain value.
zz_value zz_json_unwrap_plain(zz_value j) {
    return zz_json_unwrap(j);
}

zz_value zz_json_as_str(zz_value j, int *err) {
    zz_value v = zz_json_unwrap_plain(j);
    if (v.tag == ZZ_STR) return v;
    *err = 1;
    return zz_unit();
}

zz_value zz_json_as_int(zz_value j, int *err) {
    zz_value v = zz_json_unwrap_plain(j);
    if (v.tag == ZZ_FLOAT && v.f == (double)(int64_t)v.f) {
        return (zz_value){ZZ_INT, {.i = (int64_t)v.f}};
    }
    if (v.tag == ZZ_INT) return v;
    *err = 1;
    return zz_unit();
}

zz_value zz_json_as_float(zz_value j, int *err) {
    zz_value v = zz_json_unwrap_plain(j);
    if (v.tag == ZZ_FLOAT) return v;
    if (v.tag == ZZ_INT) return (zz_value){ZZ_FLOAT, {.f = (double)v.i}};
    *err = 1;
    return zz_unit();
}

zz_value zz_json_as_bool(zz_value j, int *err) {
    zz_value v = zz_json_unwrap_plain(j);
    if (v.tag == ZZ_BOOL) return v;
    *err = 1;
    return zz_unit();
}

// json.null() — null value.
zz_value zz_json_null(zz_value unused, int *err) {
    (void)unused; (void)err;
    return zz_json_wrap(zz_unit());
}

// ---- json utilities (pretty, type, len, keys, has, merge, deep_get,
// array_push) — mirror the VM natives in zz_stdlib/src/natives/json/mod.rs.

// Type name of a plain (unwrapped) value, matching the VM's json_type_name.
static const char *json_type_name_c(zz_value v) {
    switch (v.tag) {
    case ZZ_UNIT: return "null";
    case ZZ_BOOL: return "bool";
    case ZZ_INT:
    case ZZ_FLOAT: return "number";
    case ZZ_STR: return "string";
    case ZZ_ARRAY: return "array";
    case ZZ_DICT: return "object";
    default: return "null";
    }
}

// json.type(j) → "null" | "bool" | "number" | "string" | "array" | "object"
zz_value zz_json_type(zz_value j, int *err) {
    (void)err;
    return zz_str_static(json_type_name_c(zz_json_unwrap(j)));
}

// json.len(j) → array length or object key count (0 for scalars).
zz_value zz_json_len(zz_value j, int *err) {
    (void)err;
    zz_value v = zz_json_unwrap(j);
    if (v.tag == ZZ_ARRAY) return zz_int((int64_t)v.arr->len);
    if (v.tag == ZZ_DICT) return zz_int((int64_t)v.dict->len);
    return zz_int(0);
}

// json.keys(j) → array of object keys (empty for non-objects).
zz_value zz_json_keys(zz_value j, int *err) {
    (void)err;
    zz_value v = zz_json_unwrap(j);
    zz_value arr = zz_array_new();
    if (v.tag == ZZ_DICT) {
        for (size_t i = 0; i < v.dict->len; i++) {
            zz_dict_entry *e = &v.dict->entries[i];
            zz_array_push(arr.arr, zz_clone(e->key));
        }
    }
    return arr;
}

// json.has(j, key) → whether an object contains the key.
zz_value zz_json_has(zz_value j, zz_value key, int *err) {
    (void)err;
    zz_value v = zz_json_unwrap(j);
    if (v.tag != ZZ_DICT || key.tag != ZZ_STR) return zz_bool(false);
    size_t pos;
    return zz_bool(zz_dict_find(v.dict, key, &pos));
}

// Pretty-print a JSON value with 2-space indentation (matches the VM's
// to_json_string_pretty: empty containers inline, nested values indented).
static void json_pretty_print(SB *sb, zz_value v, int indent) {
    v = zz_json_unwrap(v);
    switch (v.tag) {
    case ZZ_UNIT:
        sb_str(sb, "null", 4);
        break;
    case ZZ_BOOL:
        sb_str(sb, v.b ? "true" : "false", v.b ? 4 : 5);
        break;
    case ZZ_INT: {
        char buf[32];
        int n = snprintf(buf, sizeof buf, "%lld", (long long)v.i);
        sb_str(sb, buf, (size_t)n);
        break;
    }
    case ZZ_FLOAT: {
        // Match the VM's `format_number` (json.rs): integral floats < 1e15
        // render without a decimal point (`1`, not `1.0`).
        char stack[ZZ_FLOAT_STACK];
        char *heap = NULL;
        size_t n = 0;
        const char *s;
        if (isfinite(v.f) && floor(v.f) == v.f && fabs(v.f) < 1e15) {
            n = snprintf(stack, sizeof stack, "%.0f", v.f);
            s = stack;
        } else {
            n = json_format_float(v.f, stack, sizeof stack);
            s = stack;
        }
        if (n >= sizeof stack) {
            heap = (char *)malloc(n + 1);
            if (!heap) {
                fprintf(stderr, "zz: out of memory (float formatting)\n");
                exit(1);
            }
            n = json_format_float(v.f, heap, n + 1);
            s = heap;
        }
        sb_str(sb, s, n);
        free(heap);
        break;
    }
    case ZZ_STR:
        sb_str(sb, "\"", 1);
        json_append_str_sb(sb, zz_str_cptr(v.s), v.s->len);
        sb_str(sb, "\"", 1);
        break;
    case ZZ_ARRAY: {
        // B15: default-constructed ZZ_ARRAY has a NULL payload; guard before
        // dereferencing ->len (the compact json_serialize already guards).
        if (!v.arr || v.arr->len == 0) { sb_str(sb, "[]", 2); break; }
        sb_str(sb, "[\n", 2);
        for (size_t i = 0; i < v.arr->len; i++) {
            for (int k = 0; k < indent + 2; k++) sb_str(sb, " ", 1);
            json_pretty_print(sb, v.arr->items[i], indent + 2);
            if (i + 1 < v.arr->len) sb_str(sb, ",", 1);
            sb_str(sb, "\n", 1);
        }
        for (int k = 0; k < indent; k++) sb_str(sb, " ", 1);
        sb_str(sb, "]", 1);
        break;
    }
    case ZZ_DICT: {
        // B15: default-constructed ZZ_DICT has a NULL payload; guard before
        // dereferencing ->len (the compact json_serialize already guards).
        if (!v.dict || v.dict->len == 0) { sb_str(sb, "{}", 2); break; }
        sb_str(sb, "{\n", 2);
        for (size_t i = 0; i < v.dict->len; i++) {
            zz_dict_entry *e = &v.dict->entries[i];
            for (int k = 0; k < indent + 2; k++) sb_str(sb, " ", 1);
            sb_str(sb, "\"", 1);
            json_append_key(sb, e->key);
            sb_str(sb, "\": ", 3);
            json_pretty_print(sb, e->val, indent + 2);
            if (i + 1 < v.dict->len) sb_str(sb, ",", 1);
            sb_str(sb, "\n", 1);
        }
        for (int k = 0; k < indent; k++) sb_str(sb, " ", 1);
        sb_str(sb, "}", 1);
        break;
    }
    default:
        sb_str(sb, "null", 4);
        break;
    }
}

// json.pretty(j) → pretty-printed JSON text (2-space indent).
zz_value zz_json_pretty(zz_value j, int *err) {
    (void)err;
    SB sb = {0};
    json_pretty_print(&sb, j, 0);
    return zz_str_owned(sb_take(&sb));
}

// json.merge(a, b) → shallow merge of two objects; b's entries win.
// Non-object inputs produce the second value (matches the VM).
zz_value zz_json_merge(zz_value a, zz_value b, int *err) {
    (void)err;
    zz_value av = zz_json_unwrap(a);
    zz_value bv = zz_json_unwrap(b);
    if (av.tag != ZZ_DICT || bv.tag != ZZ_DICT) {
        return zz_json_wrap(zz_clone(bv));
    }
    zz_value out = zz_dict_new();
    for (size_t i = 0; i < av.dict->len; i++) {
        zz_dict_entry *e = &av.dict->entries[i];
        zz_dict_set(out.dict, e->key, zz_clone(e->val));
    }
    for (size_t i = 0; i < bv.dict->len; i++) {
        zz_dict_entry *e = &bv.dict->entries[i];
        zz_dict_set(out.dict, e->key, zz_clone(e->val));
    }
    return zz_json_wrap(out);
}

// json.deep_get(j, path) → Result(Ok(Json)) / Result(Err(msg)).
// Dot-path traversal: objects by key, arrays by numeric index.
zz_value zz_json_deep_get(zz_value j, zz_value path, int *err) {
    (void)err;
    if (path.tag != ZZ_STR) return zz_variant_err(zz_str_static("expected a string path"));
    zz_value current = zz_json_unwrap(j);
    int current_owned = 0;
    const char *p = zz_str_cptr(path.s);
    size_t plen = path.s->len;
    size_t start = 0;
    while (start <= plen) {
        size_t end = start;
        while (end < plen && p[end] != '.') end++;
        size_t seg_len = end - start;
        if (seg_len == 0) { start = end + 1; continue; }
        char seg_buf[256];
        if (seg_len >= sizeof seg_buf) seg_len = sizeof seg_buf - 1;
        memcpy(seg_buf, p + start, seg_len);
        seg_buf[seg_len] = '\0';
        switch (current.tag) {
        case ZZ_DICT: {
            zz_value seg_key = zz_str_new(seg_buf, seg_len);
            size_t pos;
            if (zz_dict_find(current.dict, seg_key, &pos)) {
                if (current_owned) zz_release(&current);
                current = zz_clone(current.dict->entries[pos].val);
                current_owned = 1;
            } else {
                zz_release(&seg_key);
                if (current_owned) zz_release(&current);
                char buf[192];
                int n = snprintf(buf, sizeof buf, "key `%s` not found in path", seg_buf);
                return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
            }
            zz_release(&seg_key);
            break;
        }
        case ZZ_ARRAY: {
            char *endptr;
            long idx = strtol(seg_buf, &endptr, 10);
            if (endptr != seg_buf + seg_len) {
                if (current_owned) zz_release(&current);
                char buf[192];
                int n = snprintf(buf, sizeof buf,
                                 "expected numeric index for array in path, got `%s`", seg_buf);
                return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
            }
            if (idx < 0 || (size_t)idx >= current.arr->len) {
                if (current_owned) zz_release(&current);
                char buf[192];
                int n = snprintf(buf, sizeof buf, "index %ld out of bounds in path", idx);
                return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
            }
            current = zz_clone(current.arr->items[(size_t)idx]);
            current_owned = 1;
            break;
        }
        default: {
            if (current_owned) zz_release(&current);
            char buf[192];
            int n = snprintf(buf, sizeof buf, "cannot traverse into `%s` in path",
                             json_type_name_c(current));
            return zz_variant_err(zz_str_owned(copy_cstr(buf, (size_t)n)));
        }
        }
        start = end + 1;
    }
    return zz_variant_ok(zz_json_wrap(current));
}

// json.array_push(j, val) → new array with val appended. Plain values are
// converted to JSON (unit=null, bool, int/float, str, array, dict pass
// through; JSON values are unwrapped).
zz_value zz_json_array_push(zz_value j, zz_value val, int *err) {
    zz_value v = zz_json_unwrap(j);
    if (v.tag != ZZ_ARRAY) {
        *err = 1;
        return zz_unit();
    }
    zz_value item = zz_json_unwrap(val);
    zz_value out = zz_array_new();
    for (size_t i = 0; i < v.arr->len; i++) {
        zz_array_push(out.arr, zz_clone(v.arr->items[i]));
    }
    zz_array_push(out.arr, zz_clone(item));
    return zz_json_wrap(out);
}

// math.abs(v)
