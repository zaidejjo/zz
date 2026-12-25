# Built-ins (no import)

| Function | Signature | Notes |
|---|---|---|
| `print` / `println` | `(...values: T) -> unit` | Variadic: prints every argument space-separated (`println()` prints only a newline). Unwrap one layer: `.ok(v)`/`.some(v)` print `v`, bare `.none` prints `none`. Bare `.err` aborts — `match` it. Bare fn value is a compile error. **Call-site only:** bare-name `print(...)`/`println(...)` are variadic; `print`/`println` are taken names — using them as a value (e.g. `f := print`) is a compile error (`Z0002: cannot use generic function ... as a value`), not a 1-arg binding. Use bare `print(...)` for variadic calls. `std.io.print`/`std.io.println` are not importable (`std.io` is not a registered module) and are 1-arg only. Bare `print`/`println`/`input` are builtins; builtin function names are taken, so declaring a variable with a builtin name (`print := 5`) is a compile error (Z0025). **A module-level `func print(...)` fully overrides bare `print` for ALL arities** — not just the arity it defines. Once `func print(a, b)` exists, `print("a")` (1-arg) and `print("a","b","c")` (3-arg) fail with Z0021 against the user's signature; they do NOT fall back to the builtin's variadic path. Name it differently (e.g. `my_print`) if you want to keep the builtin. **Thread-safety:** `print`/`println` write directly to stdout without locking; concurrent calls from multiple tasks (via `task.spawn`) may interleave output. External synchronization is required for atomic lines. **Buffering:** `print`/`println` are unbuffered: each call writes to stdout immediately. For print-heavy loops, build a string and call `print` once, or wait for a future `Writer` type. |
| `input` | `(prompt: str) -> str` | Line from stdin. Takes exactly one prompt argument — `input()` is not valid (`print`/`println` are variadic; `input` is not). |
| `typeof` | `(v: T) -> str` | Name string: `"int"`, `"str"`, `"bytes"`, ... |
| `str` | `(v: T) -> str` | Keeps wrappers (`.ok(1)` stays `".ok(1)"`, unlike `println`). |
| `int` | `(v: T) -> Option<int>` | Parse/convert; `.none` on failure. Use `??` fallback. |
| `float` | `(v: T) -> Option<float>` | Same as `int`. |
| `len` | `(v: T) -> int` | Arrays, tuples, bytes, strings (chars), dicts, ranges. |
| `range` | `(stop)` / `(start, stop)` / `(start, stop, step)` | `range(5)` is `0..5`. |
| `map` | `(arr, f) -> [U]` | Also `std.vec`. |
| `filter` | `(arr, pred) -> [T]` | Also `std.vec`. |
| `enumerate` | `(arr)` | Index+value pairs. Also `vec.enumerate`. |
| `zip` | `(a, b)` | Pair elements. |
| `clone` | `(v: T) -> T` | Pin an independent deep copy. |
| asserts | `assert`, `assert_eq`, `assert_ne`, ... | Bare and `std.test.*`. See [Test](test.md). |

```zz
println("hello")
println("value:", 42, true)   // value: 42 true
name := input("name: ")
println("hi {name}, len {len(name)}")

n := int("42") ?? 0
f := float("3.14") ?? 0.0

evens := [x for x in range(10) if x % 2 == 0]
doubled := map([1, 2, 3], |x| x * 2)
```

## Option / Result methods

Available via method dispatch on variant values:

```zz
x := .some(42)
x.unwrap()          // 42
x.unwrap_or(0)      // 42
x.expect("missing") // 42

y: Option<int> = .none
y.unwrap_or(0)      // 0

ok := .ok(42)
ok.unwrap_or(0)     // 42
e: Result<int, str> = .err("boom")
e.unwrap_or(0)      // 0
```

`unwrap`/`expect` panic on the wrong variant. Prefer `match`, `?`, or `unwrap_or`.
