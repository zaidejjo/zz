# ZZ Lint Decorator Reference — `@lint` (v1)

This document describes the `@lint` decorator platform, implemented in v1 of the ZZ
compiler. It covers syntax, lint groups, levels, CLI flags, scoping rules, dead
suppression, error codes, and examples.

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
checker in v1.

## 2. Lint Groups

| Group | What it covers | Example |
|-------|---------------|---------|
| `unused` | Unused variables, unused imports (via `Style`), dead parameter mutation | `x := 1; return 0` |
| `match` | Match exhaustiveness / redundant arms | `match x { 1 => 1, 1 => 2, _ => 3 }` |
| `naming` | Shadowing, typo suggestions, case conventions | (no emission sites in v1) |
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
`@lint` decorators override per-declaration-function-body only. There is no
inheritance between declarations.

## 4. CLI Flags

| Flag | Scope | Precedence |
|------|-------|------------|
| `--allow <group>` | Program-wide | Base level; `@lint(allow = ...)` overrides per function |
| `--deny <group>` | Program-wide | Base level; `@lint(deny = ...)` overrides per function |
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

## 5. Scope Rules (v1)

`@lint` decorators are **function-scoped in v1**. They apply only to the
decorated function's body. They do **NOT** apply to:

1. **The function's own "unused function" warning** (declaration-level) — a
   top-level function that is never called is still flagged as unused even if
   its body has `@lint(allow = unused)`.

2. **Struct / enum / trait / alias declarations** — decorators on these are
   not processed by the lint merge in v1. The decorator is preserved on the AST
   node but has no effect on lint levels.

3. **Module-level warnings** — unused imports (`Style` group) at module scope
   are controlled by CLI flags (`--allow style`/`--deny style`), not by
   `@lint(allow = style)` on a function. The decorator only affects the
   function's own body.

### What `@lint` does affect inside a function body

- Unused variable warnings (`Unused` group)
- Match redundancy/exhaustiveness warnings (`Match` group)
- Naming-related diagnostics (`Naming` group) — no emission sites in v1
- Style-related diagnostics (`Style` group) — e.g., dead parameter mutation

## 6. Dead Suppression — Z0083

When `--warn-dead-suppression` is enabled, the checker detects `@lint(allow =
<group>)` decorators that suppress nothing and emits:

```
warning: Z0083: @lint(allow = 'unused') on 'module.func' suppresses nothing
```

This fires when:
- The group's base level is `Warn` or `Deny` (diagnostics are enabled), AND
- The decorator sets the group to `Allow`, AND
- No diagnostic in that group was actually suppressed inside the function body

### Example

```zz
@lint(allow = unused)
func f() -> int {
    return 0      // no unused variable to suppress
}
```

```
warning: Z0083: @lint(allow = 'unused') on 'demo.f' suppresses nothing
  --> demo.zz:1:1
   |
 1 | @lint(allow = unused)
   | ^^^^^^^^^^^^^^^^^^^^^
```

Dead suppression is checked per group, per function, at scope exit. It applies
to all four groups (`unused`, `match`, `naming`, `style`).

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

// Case B: @lint(allow = unused) suppresses unused variable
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

func main() -> int {
    return case_a() + case_b() + case_c() + case_d() + case_e()
}
```

### `zz check demo.zz` (default)

```
warning: Z0037: unused variable `x` is never read
  --> demo.zz:3:5

error: Z0037: unused variable `x` is never read
  --> demo.zz:11:5

warning: Z0038: unused import `fs`
  --> demo.zz:21:1
```

### `zz check --warn-dead-suppression demo.zz`

```
warning: Z0037: unused variable `x` is never read
  --> demo.zz:3:5

error: Z0037: unused variable `x` is never read
  --> demo.zz:11:5

warning: Z0083: @lint(allow = 'unused') on 'demo.case_d' suppresses nothing
  --> demo.zz:17:1

warning: Z0038: unused import `fs`
  --> demo.zz:21:1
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

## 9. Known Limitations (v1)

1. **Function-only decorators**: `@lint` decorators only affect function
   bodies. They do not work on struct, enum, trait, or alias declarations.
2. **Dead suppression is function-scoped**: Z0083 only fires for `@lint` on
   functions, at function scope exit. It does not cover module-level or
   declaration-level diagnostics.
3. **`Unused` group does not cover unused imports**: Unused imports are under
   `Style`, not `Unused`. Use `@lint(allow = style)` (on CLI only, since
   `@lint` decorators don't affect module scope) or `--allow style`.
4. **`Naming` group has no emission sites**: `@lint(allow = naming)` is
   accepted but has no effect in v1.
5. **No declaration-level control**: You cannot use `@lint` to suppress an
   "unused function" warning on the function itself.

## 10. Roadmap (v2)

v2 will extend `@lint` to non-function declarations (struct/enum/trait/alias)
and declaration-level diagnostics (unused function, unused struct, etc.).
See the v2 design discussion for details.

---
*This document describes v1 of the `@lint` decorator platform. For the syntax
delta, see `docs/superpowers/plans/lint-decorator-delta.md`.*