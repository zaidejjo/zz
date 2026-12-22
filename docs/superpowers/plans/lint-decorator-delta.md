# Lint Decorator Syntax Delta — `@lint` / `@format` / `@doc`

Unified decorator grammar for v1: `@lint`, `@format`, `@doc` all share one shape:

```
Decorator { path, args: [], named: [(key, value)] }
```

That is, `@lint(allow = unused)` parses to `Decorator { path: ["lint"], args: [], named: [("allow", "unused")] }`.

## Rules

- Positional args are NOT allowed for `@lint`, `@format`, `@doc`.
- Key/value tables are shared across all three decorators (v1 key/value sets listed below).
- The parser is tool-agnostic: it does not hard-code `@lint`/`@format`/`@doc`. Any future tool decorator (`@bench`, …) must use the same `@<tool>(<action> = <target>)` shape.

## Unified error messages

| # | Code | Trigger | Message |
|---|------|---------|---------|
| 1 | Z0080 | unknown key | `error: unknown <tool> action '<key>'` |
| 2 | Z0081 | unknown/invalid value | `error: invalid <tool> target '<value>' for action '<key>'` |
| 3 | — | missing value | `error: @<tool> action '<key>' requires a target` |
| 4 | — | positional arg | `error: @<tool> does not accept positional arguments` |

## Error codes Z0080–Z0083

**Code-shift audit (Z0079 → Z0080–Z0083).** Z0079 (`ErrorCode(79)`) is already assigned to `unused_struct` in `crates/zz_diag_core/src/lib.rs:720` and reverse-mapped at `:844`. The delta's escape hatch applies: "If 79–82 were taken, shift to the next free contiguous block." The codes therefore start at 80, not 79. This shift is intentional and matches the catalog entries actually registered (`unknown_lint_group`=80, `invalid_lint_level`=81, `duplicate_lint_key`=82, `dead_lint_suppression`=83).

| Code | Kind | Meaning |
|------|------|---------|
| Z0080 | `unknown_lint_group` | `@lint(<unknown> = …)` — key is not a known lint action/group |
| Z0081 | `invalid_lint_level` | `@lint(<key> = <value>)` — value is not a valid level/target for that action |
| Z0082 | `duplicate_lint_key` | `@lint(allow = unused, allow = match)` — same key repeated |
| Z0083 | `dead_lint_suppression` | `@lint(allow = …)` on a group that has no emitted warning in that scope |

## `@lint` key/value table (v1)

| Action (key) | Valid target (value) | Effect |
|--------------|----------------------|--------|
| `allow` | `unused`, `match`, `naming`, `style` | Suppress that lint group inside this declaration's body only |
| `deny` | `unused`, `match`, `naming`, `style` | Upgrade that lint group to an error inside this declaration's body only |

CLI flags (`--allow`/`--deny`/`--warn`) remain the base; `@lint` overrides per declaration. No inheritance between declarations. `@expect` is deferred to a follow-up.

## v1 scope

- `@lint` IS implemented in v1.
- `@format`/`@doc` are NOT implemented in v1 — this delta fixes the syntax contract only (parsing shape, error messages, codes) so v1 and future tool decorators share one grammar.
