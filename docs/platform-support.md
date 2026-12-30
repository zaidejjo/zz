# ZZ platform support

The supported host matrix is **Linux, macOS, and Windows on `x86_64` and `aarch64`**, native builds only — cross-compiling from one host to another is a separate project.

## Supported hosts and toolchains

| Host | Architectures | Toolchain paths |
|------|---------------|-----------------|
| Linux | x86_64, aarch64 | system `clang` (18+) or `zig cc` (bundled) |
| macOS | x86_64, aarch64 | system `clang` (18+) or `zig cc` (bundled) |
| Windows | x86_64, aarch64 | system Clang/MSVC, or bundled `zig cc` (GNU ABI) |

The compiler and VM itself are pure-Rust bytecode interpretation and need **no** C toolchain on any host: `zz run`, `zz check`, `zz test`, the REPL, `zz-lsp`, and `zz pm` all work natively everywhere.

AOT builds (`zz build`, `zz run --native`, `zz test --engine native`) lower HIR → C → clang/zig cc → native binary. They need a C toolchain:

- **Linux/macOS:** system `clang` (or bundled/managed `zig cc`) works out of the box.
- **Windows:** two paths ship in release zips.
  - System Clang + MSVC toolchain → MSVC ABI target (`x86_64-pc-windows-msvc`) linking `zz_native_rt.lib` and the MSVC runtime archive set.
  - Bundled `zig cc` → GNU ABI target (`x86_64-windows-gnu`) linking the GNU runtime archive and bundled MinGW libc/headers. Without an installed MSVC SDK, this is the zero-setup path; `zig cc -target x86_64-windows-msvc` cannot supply MSVC libc.

`--cc clang` and `--cc zig` force their provider and fail with an actionable message when unavailable rather than silently mixing ABIs.

## VM vs AOT: what works where

The VM and AOT share one C runtime header set (`RUNTIME_H` + `RUNTIME_C`), so any program that stays within portable stdlib surface produces bit-identical output under both engines on every host.

**Everything below works on all six hosts in VM mode:**

- `std.io`, `std.str`, `std.vec`, `std.map`, `std.fs`, `std.env`, `std.process`, `std.time`, `std.math`, `std.regexp`, `std.json`, `std.url`, `std.uuid`, `std.encoding`, `std.log`, `std.sys`
- `std.net` TCP, TLS client, DNS; `std.http` client; `std.sqlz`/`std.pg` (sqlite embedded, postgres via staticlib)
- `std.crypto`, `std.tls_*`, `std.flag`, `std.hash`, `std.base64`
- The FFI plugin system (VM `dlopen`/`LoadLibrary`, declarative `backend = "cc"`/`"rust"` builds)

**AOT behavior:**

- Portable programs run identically in AOT on every host.
- `std.http.server` / `http.listen` (AOT socket server) is concurrent on Linux (`epoll` workers) and macOS (`poll` workers), and runs a concurrent accept-based loop on Windows.
- `std.term` raw mode / `read_key` / `get_size` / `poll`, `std.signal` yield-point delivery (console control + `raise`/`install`/`pending`/`run_pending`), `std.pty` pseudo-terminals and `process.spawn_pty`, and `std.net` AF_UNIX sockets have real native implementations on Windows.
- All-platform gaps remain VM-only only when the runtime cannot be ported to a host at all (for example POSIX-only signal numbers, abstract Unix socket names, or `/dev/pts` paths are Unix-only constructs). They are documented per-API, not silently unsupported on one OS.

Optional libcurl/sqlite3 AOT dependencies stay user-supplied exactly as on Linux/macOS: programs that never reach those natives link nothing extra; programs that do need dev headers/libraries present (`libcurl4-openssl-dev libsqlite3-dev`, `brew install curl sqlite`, `vcpkg install curl sqlite3`).

## Unavoidable OS differences (documented, tested)

These are intentional divergences between hosts, not bugs:

- Executable suffix: `zz` vs `zz.exe`; built binaries get `.exe` on Windows targets.
- Path separators, drive letters, UNC paths, and case-insensitive filesystems on Windows.
- Windows file locking/rename rules: an open (or running) `.exe` cannot be overwritten; `zz upgrade` and `zz watch` use move-aside/rollback and deferred cleanup instead of direct replacement.
- Console vs redirected stdout/stderr line endings and encoding (UTF-8 throughout; raw terminal handling differs per host).
- POSIX signal numbers are Unix-only; Windows maps Ctrl+C/Ctrl+Break/close events to documented portable signal numbers via `SetConsoleCtrlHandler`.
- Abstract Unix socket names (`@name`) and `/dev/pts` device paths are Unix-only; Windows uses temp socket files under `env.tmp_dir()` and `conpty:<id>`-style PTY tokens.
- PTY semantics: Unix exposes master/slave fd pairs; Windows exposes master I/O token + a slave attach token (ConPTY). The slave token is not directly readable/writable; `grantpt`/`unlockpt` are successful no-ops and `ptsname` returns a stable token.
- Minimum Windows version: Windows 10 1809 / Server 2019 for ConPTY and AF_UNIX sockets; older systems return a clear unsupported error rather than crashing.

## Remaining VM-only gaps (all platforms)

These are documented gaps that apply identically on Linux, macOS, and Windows — they are not Windows-specific omissions:

- AOT TLS listeners (`http.listen_tls`): rustls bridge gap; the VM server works everywhere, AOT returns a clear error.
- AOT MySQL client and WebSocket/fetch-insecure: deliberate AOT gaps.

Closing these is a separate project and requires no host-specific work.

## Verification

CI runs all six host/architecture legs with `native: true` and fails on any host-based blanket skip. Remaining skips are explicit fixture tags (`// platform: unix` for genuinely POSIX-only behavior) with reasons, audited by `batch_inventory_complete`. See `.github/workflows/ci.yml` and `crates/zz_cli/tests/batch_lists.rs`.
