# ZZ Lint Decorator Reference — `@lint` (v1 + v2)

This document describes the `@lint` decorator platform. v1 covers functions
(body-scoped only). v2 extends `@lint` to all declaration types (struct, enum,
trait, alias) with declaration-scoped suppression. It covers syntax, lint
groups, levels, CLI flags, scoping rules, dead suppression, error codes, and
examples.

## 1. Syntax

```
@lint(<action> = <group>)
```

- **Action** (`<action>`): `allow` or `deny`
- **Group** (`<group>`): one of `unused`, `match`, `naming`, `style`
- The value must be a string literal or bare identifier matching a group name.
  - `@lint(allow = unused)` — bare identifier
  - `@lint(allow = "match")` — string literal (required when the group name is a
    ZZ keyword like `match`)
- Positional arguments are **not** accepted: `@lint(unused)` is a parse error.
- Multiple actions may appear in one decorator: `@lint(allow = unused, deny = match)`
- Duplicate action keys are an error: `@lint(allow = unused, allow = match)` → Z0082

The parser is tool-agnostic: `@format` and `@doc` share the same
`@<tool>(<action> = <target>)` grammar, but only `@lint` is interpreted by the
checker.

### Declaration positions

`@lint` may appear before any of these declarations:

```zz
@lint(allow = unused)
func f() -> int { return 0 }

@lint(deny = unused)
struct Point { x: int, y: int }

@lint(allow = unused)
enum E { A, B }

@lint(deny = match)
trait Draw { func draw(self) -> int }

@lint(allow = unused)
type Alias = int
```

## 2. Lint Groups

| Group | What it covers | Example |
|-------|---------------|---------|
| `unused` | Unused variables, dead parameter mutation, unused function/struct/enum/trait/alias, unused struct field, unused enum variant | `x := 1; return 0` |
| `match` | Match exhaustiveness / redundant arms | `match x { 1 => 1, 1 => 2, _ => 3 }` |
| `naming` | Shadowing, typo suggestions, case conventions | (no emission sites yet) |
| `style` | Dead mutation, import hygiene, HTTP route validation | `import std.fs` (unused) |

Note: unused imports are classified under `Style` (per `LevelSet` doc), so
`@lint(allow = style)` or `--allow style` suppresses unused-import warnings.

## 3. Levels

| Level | Semantics |
|-------|-----------|
| `Warn` (default) | Emit a diagnostic at warning severity |
| `Allow` | Suppress the diagnostic entirely |
| `Deny` | Upgrade the diagnostic to an error |

CLI flags (`--allow`/`--deny`/`--warn`) set base levels program-wide.
`@lint` decorators override per-declaration scope only. There is no
inheritance between declarations — levels set on one declaration do not
leak to the next.

## 4. CLI Flags

| Flag | Scope | Precedence |
|------|-------|------------|
| `--allow <group>` | Program-wide | Base level; `@lint(allow = ...)` overrides per declaration |
| `--deny <group>` | Program-wide | Base level; `@lint(deny = ...)` overrides per declaration |
| `--warn <group>` | Program-wide | Resets group to `Warn` (default) |
| `--warn-dead-suppression` | Program-wide | Enables Z0083 dead-suppression warnings |

### Examples

```bash
# Suppress unused-var warnings everywhere
zz check --allow unused src/

# Upgrade unused-var warnings to errors everywhere
zz check --deny unused src/

# Reset unused to default Warn
zz check --warn unused src/

# Enable dead-suppression warnings (Z0083)
zz check --warn-dead-suppression src/

# Combine
zz check --allow unused --deny match --warn-dead-suppression src/
```

## 5. Scope Rules (v1 + v2)

### Body-scoped (v1, functions only)

Inside a function body, `@lint` affects:

- Unused variable warnings (`Unused` group)
- Match redundancy/exhaustiveness warnings (`Match` group)
- Naming-related diagnostics (`Naming` group) — no emission sites yet
- Style-related diagnostics (`Style` group) — e.g., dead parameter mutation

Body-scoped `@lint` does **NOT** affect:

1. **The function's own "unused function" warning** (declaration-level) — a
   top-level function that is never called is still flagged as unused even if
   its body has `@lint(allow = unused)`. See Decision #9 below.

2. **Module-level warnings** — unused imports (`Style` group) at module scope
   are controlled by CLI flags (`--allow style`/`--deny style`), not by
   `@lint(allow = style)` on a function.

### Declaration-scoped (v2, all declaration types)

In v2, `@lint` on a `struct`, `enum`, `trait`, or `alias` declaration controls
the declaration-level diagnostics for that declaration:

| Declaration | Diagnostics controlled |
|-------------|----------------------|
| `struct` | Unused struct, unused struct field |
| `enum` | Unused enum, unused enum variant |
| `trait` | Unused trait |
| `alias` (type) | Unused type alias |

Decision #9: `@lint(allow = unused)` on a function suppresses both body-scoped
unused-variable warnings **and** the declaration-level "unused function"
warning. This matches Rust's `#[allow(dead_code)]` semantics — allowing the
`unused` group on a declaration silences all unused-related diagnostics for
that declaration, not just the body-scoped ones.

### Pub items

Pub items (`pub struct`, `pub enum`, `pub trait`, `pub alias`) may be used
externally, so they are never flagged as "unused" at the declaration level.
`@lint(allow = unused)` on a pub item has no effect on unused-item detection
(because there is none), but it can still suppress body-scoped warnings for
functions. Fields/variants inside pub items can still be flagged as unused
unless `@lint(allow = unused)` is applied to the containing declaration.

### No leakage

Levels set by `@lint` on one declaration do not leak to the next declaration.
Each declaration is checked independently.

## 6. Dead Suppression — Z0083

When `--warn-dead-suppression` is enabled, the checker detects `@lint(allow =
<group>)` decorators that suppress nothing and emits:

```
warning: Z0083: @lint(allow = 'unused') on 'module.decl' suppresses nothing
```

This fires when:
- The group's base level is `Warn` or `Deny` (diagnostics are enabled), AND
- The decorator sets the group to `Allow`, AND
- No diagnostic in that group was actually suppressed for this declaration

### Functions

For functions, Z0083 is checked at function scope exit: if `@lint(allow = G)`
is present but no body-scoped diagnostic of group G was suppressed, Z0083
fires.

### Non-function declarations (v2)

For structs, enums, traits, and aliases, Z0083 checks whether the
declaration-level diagnostic(s) for that declaration were suppressed. For
example, `@lint(allow = unused)` on an unused struct that is actually used
elsewhere suppresses nothing → Z0083 fires.

Z0083 does **not** fire for `@lint(deny = G)` — deny upgrades diagnostics, it
does not suppress them.

Dead suppression is checked per group, per declaration, at scope exit. It
applies to all four groups (`unused`, `match`, `naming`, `style`).

## 7. Error Codes

| Code | Kind | Trigger | Example message |
|------|------|---------|-----------------|
| Z0080 | `unknown_lint_group` | `@lint(<unknown> = …)` — action is not `allow` or `deny` | `error: unknown lint action 'bogus'` |
| Z0081 | `invalid_lint_level` | `@lint(<key> = <value>)` — target is not a valid group | `error: invalid lint target 'bogus' for action 'allow'` |
| Z0082 | `duplicate_lint_key` | Same action key repeated in one decorator | `error: duplicate lint key 'allow'` |
| Z0083 | `dead_lint_suppression` | `@lint(allow = …)` suppresses nothing | `warning: @lint(allow = 'unused') on 'demo.f' suppresses nothing` |

Code-shift audit: Z0079 (`ErrorCode(79)`) is pre-assigned to `unused_struct`.
Per the delta's escape hatch, codes start at 80 (not 79).

## 8. Before/After Example

### Example file (`demo.zz`)

```zz
// Case A: unused variable, default Warn
func case_a() -> int {
    x := 42
    return 0
}

// Case B: @lint(allow = unused) suppresses unused variable AND unused-function warning
@lint(allow = unused)
func case_b() -> int {
    x := 42
    return 0
}

// Case C: @lint(deny = unused) upgrades to Error
@lint(deny = unused)
func case_c() -> int {
    x := 42
    return 0
}

// Case D: dead suppression (@lint allows nothing to suppress)
@lint(allow = unused)
func case_d() -> int {
    return 0
}

// Case E: unused import at global scope (Style group)
import std.fs
func case_e() -> int {
    return 0
}

// Case F: @lint on struct — declaration-level suppression
@lint(allow = unused)
struct UnusedStruct { x: int }

// Case G: @lint(deny = unused) on used struct — no effect (already used)
@lint(deny = unused)
struct UsedStruct { x: int }
func use_it(s: UsedStruct) -> int { return s.x }

func main() -> int {
    return case_a() + case_b() + case_c() + case_d() + case_e() + use_it(UsedStruct { x: 1 })
}
```

### `zz check demo.zz` (default)

```
warning: Z0037: unused variable `x` is never read
  --> demo.zz:3:5

error: Z0037: unused variable `x` is never read
  --> demo.zz:11:5

warning: Z0038: unused import `fs`
  --> demo.zz:23:1

warning: unused struct `UnusedStruct`
  --> demo.zz:28:1
```

### `zz check --warn-dead-suppression demo.zz`

```
warning: Z0037: unused variable `x` is never read
  --> demo.zz:3:5

error: Z0037: unused variable `x` is never read
  --> demo.zz:11:5

warning: Z0038: unused import `fs`
  --> demo.zz:23:1

warning: Z0083: @lint(allow = 'unused') on 'demo.case_d' suppresses nothing
  --> demo.zz:17:1

warning: Z0083: @lint(allow = 'unused') on 'demo.UnusedStruct' suppresses nothing
  --> demo.zz:28:1
```

### `zz check --allow style demo.zz`

```
warning: Z0037: unused variable `x` is never read
  --> demo.zz:3:5

error: Z0037: unused variable `x` is never read
  --> demo.zz:11:5

warning: Z0083: @lint(allow = 'unused') on 'demo.case_d' suppresses nothing
  --> demo.zz:17:1
```
*(unused import `fs` is suppressed — `Style` group set to `Allow`)*

## 9. Known Limitations

1. **`Unused` group does not cover unused imports**: Unused imports are under
   `Style`, not `Unused`. Use `@lint(allow = style)` (on CLI only, since
   `@lint` decorators don't affect module scope) or `--allow style`.

2. **`Naming` group has no emission sites**: `@lint(allow = naming)` is
   accepted but has no effect yet.

3. **`@lint` on pub items has no effect on unused-item detection**: Pub items
   are never flagged as unused at declaration level since they may be used
   externally.

4. **No cross-declaration inheritance**: Levels set by `@lint` on one
   declaration do not affect another declaration, even nested ones (e.g.,
   `@lint` on an outer struct does not affect its fields).

## 10. Migration from v1

If you were using `@lint` on functions in v1, nothing changes — body-scoped
behavior is identical. v2 adds the ability to put `@lint` on `struct`, `enum`,
`trait`, and `type` declarations to control their declaration-level unused
diagnostics.

The previous v1 limitation ("function-only decorators") is removed in v2.
See the v2 design discussion for details.

---
*This document describes v1 + v2 of the `@lint` decorator platform. For the
syntax delta, see `docs/superpowers/plans/lint-decorator-delta.md`.*