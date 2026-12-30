# Time — `std.time`

Clocks, sleeps, durations, and calendar dates. `DateTime` is a wall-clock
struct; `Instant` is a monotonic clock reading; `Duration` is a signed
time span. All parse/format ops are UTC RFC3339 (`...Z`) only.

```zz
import std.time
```

## Purpose

`std.time` provides wall-clock and monotonic time, cooperative sleeps
(yield green threads), typed durations, monotonic instants, and
calendar-date math. Use `Instant` for elapsed time and timeouts — the
wall clock can jump, so `DateTime`-based `since`/`until` are not
suitable for timeouts.

## Quickstart

```zz
import std.time

start := time.instant()
time.sleep(time.millis(150))
println("slept {start.elapsed().to_str()}")

deadline := time.instant().add(time.secs(2))
while !deadline.remaining().is_zero() {
    time.sleep(time.millis(100))
}

d := time.parse_rfc3339("2024-02-29T12:30:45Z")
println(time.format_rfc3339(d))  // 2024-02-29T12:30:45Z
println(time.since(d).to_str())
```

## Durations

A `Duration` is a signed span of nanoseconds. Constructors saturate at
`int` min/max:

| Constructor | Description |
|---|---|
| `time.nanos(n)` | Duration from nanoseconds |
| `time.micros(n)` | Duration from microseconds |
| `time.millis(n)` | Duration from milliseconds |
| `time.secs(n)` | Duration from seconds |
| `time.minutes(n)` | Duration from minutes |
| `time.hours(n)` | Duration from hours |

```zz
d := time.millis(150)   // 150 milliseconds
d := time.secs(2)       // 2 seconds
d := time.hours(1)      // 1 hour
```

### Duration methods

| Method | Result | Description |
|---|---|---|
| `d.as_nanos()` | `int` | Nanoseconds, truncated toward zero |
| `d.as_micros()` | `int` | Microseconds, truncated toward zero |
| `d.as_millis()` | `int` | Milliseconds, truncated toward zero |
| `d.as_secs()` | `int` | Seconds, truncated toward zero |
| `d.add(o)` | `Duration` | Saturating add |
| `d.sub(o)` | `Duration` | Saturating subtract |
| `d.mul(n)` | `Duration` | Saturating multiply by `int` |
| `d.div(n)` | `Duration` | Divide by `int` (traps on zero) |
| `d.abs()` | `Duration` | Absolute value (min saturates to max) |
| `d.cmp(o)` | `int` | `-1`, `0`, or `1` |
| `d.is_zero()` | `bool` | True when zero |
| `d.is_negative()` | `bool` | True when negative |
| `d.to_str()` | `str` | Human-readable (e.g. `1h30m`, `1.5s`, `999ns`) |

## Instant

`time.instant()` reads the monotonic clock. Meaningful only within one
process — never formatted as a date.

| Method | Result | Description |
|---|---|---|
| `i.elapsed()` | `Duration` | Time since `i` (never negative) |
| `i.sub(earlier)` | `Duration` | Signed difference `i - earlier` |
| `i.add(d)` | `Instant` | Saturating add (deadlines) |
| `i.remaining()` | `Duration` | Time until `i` (zero once passed) |

## Sleep

`time.sleep(d: Duration)` sleeps cooperatively (yields green threads).

- Zero or negative durations return immediately.
- Positive durations round up to microseconds so the sleep is never
  shorter than requested.

```zz
time.sleep(time.millis(150))   // sleep 150 ms
time.sleep(time.secs(1))       // sleep 1 second
time.sleep(time.nanos(0))      // no-op
time.sleep(time.nanos(-5))     // no-op
```

## since / until

Wall-clock durations relative to a `DateTime`:

| Function | Result | Description |
|---|---|---|
| `time.since(d)` | `Duration` | `now - d` (past date → positive) |
| `time.until(d)` | `Duration` | `d - now` (past date → negative) |

Both use the wall clock and saturate on seconds→nanoseconds. Sub-second
precision comes from `now_nanos`. Documented: use `Instant` for elapsed
time and timeouts — the wall clock can jump.

## Clocks

| Function | Signature | Description |
|---|---|---|
| `time.now_ms` | `time.now_ms() -> int` | ms since epoch |
| `time.now_millis` | `time.now_millis() -> int` | ms since epoch |
| `time.now_secs` | `time.now_secs() -> int` | seconds since epoch |
| `time.now_nanos` | `time.now_nanos() -> int` | nanos since epoch |
| `time.now_micros` | `time.now_micros() -> int` | micros since epoch |
| `time.monotonic_nanos` | `time.monotonic_nanos() -> int` | Monotonic clock |
| `time.instant` | `time.instant() -> Instant` | Monotonic clock reading |

## Calendar dates

`DateTime` is a struct with fields `year`, `month`, `day`, `hour`,
`min`, `sec`. Construct with `DateTime{year: 2024, month: 2, day: 29,
...}`.

| Function | Signature | Description |
|---|---|---|
| `time.now_utc()` | `DateTime` | Current UTC time |
| `time.from_unix_secs(s)` | `DateTime` | From unix seconds |
| `time.to_unix_secs(d)` | `int` | To unix seconds |
| `time.diff_secs(a, b)` | `int` | `a - b` in seconds |
| `time.add_secs(d, n)` | `DateTime` | Add seconds |

### DateTime methods

| Method | Result | Description |
|---|---|---|
| `d.to_map()` | `{str: int}` | Fields as dict |
| `d.format_rfc3339()` | `str` | UTC RFC3339 |
| `d.add_days(n)` | `DateTime` | Add N days (leap-correct) |
| `d.diff_days(b)` | `int` | Days between |
| `d.to_epoch_days()` | `int` | Days since epoch |

### Calendar helpers

| Function | Signature | Description |
|---|---|---|
| `time.is_leap(y)` | `bool` | Gregorian leap year |
| `time.days_in_month(y, m)` | `int` | Month length |
| `time.date_valid(y, m, d)` | `bool` | Range check |

## Migration

| Old call | New call | Notes |
|---|---|---|
| `time.sleep_ms(ms)` | `time.sleep(time.millis(ms))` | `sleep_ms` removed |
| `time.sleep_micros(us)` | `time.sleep(time.micros(us))` | `sleep_micros` removed |
| `time.sleep(d: int)` | `time.sleep(d: Duration)` | `d` is now a `Duration` |
| `time.to_micros(d)` | `d.as_micros()` | `to_micros` removed |
| `time.to_millis(d)` | `d.as_millis()` | `to_millis` removed |
| `time.to_secs(d)` | `d.as_secs()` | `to_secs` removed |
| `time.to_nanos(d)` | `d.as_nanos()` | `to_nanos` removed |
| `time.micros(us)` | `time.micros(us)` | Returns `Duration`, not `int` |
| `time.millis(ms)` | `time.millis(ms)` | Returns `Duration`, not `int` |
| `time.secs(s)` | `time.secs(s)` | Returns `Duration`, not `int` |

## Gotchas

- **Parse/format are UTC RFC3339 (`...Z`) only** — no time zones, no locale.
- **`DateTime` is a struct** — access fields with `d.year`, not `d["year"]`.
- **`time.micros/millis/secs` return `Duration`** — not plain `int` microseconds.
- **`sleep_ms`/`sleep_micros`/`to_*` are removed** — see migration table above.
- **`sleep_ms`/`sleep` are cooperative** — they yield green threads, never block the OS thread.
- **Use `Instant` for elapsed time and timeouts** — the wall clock can jump, so `DateTime`-based `since`/`until` are not suitable for deadlines.
- **`to_epoch_days`/`from_epoch_days`** use the civil calendar algorithm (Howard Hinnant).

## Production patterns

```zz
import std.time

// Measure elapsed with a monotonic instant
start := time.instant()
// ... work ...
println("elapsed {start.elapsed().to_str()}")

// Deadline loop
deadline := time.instant().add(time.secs(5))
while !deadline.remaining().is_zero() {
    time.sleep(time.millis(100))
}

// Validate before using
d := time.parse_rfc3339("2024-02-29T12:30:45Z")
if time.date_valid(d.year, d.month, d.day) {
    // safe to use d
}
```
