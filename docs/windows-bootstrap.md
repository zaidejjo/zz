# Windows Bootstrap

Setting up a Windows development environment for the ZZ compiler. ZZ's AOT
backend uses Clang (or `zig cc`) on every target, so Windows builds use
clang-cl — no MSVC-only branches.

---

## Prerequisites

| Tool | Version | Install |
|------|---------|---------|
| Rust | stable | `rustup-init.exe` from rustup.rs |
| Clang | >= 15 | LLVM installer or `winget install LLVM` |
| Zig (optional) | >= 0.13 | `winget install Zig` (provides `zig cc`) |
| Git | >= 2.30 | `winget install Git` |
| PowerShell | 5.1+ | Built in |

Recommended one-liner (PowerShell, Administrator):

```powershell
winget install Rustlang.Rustup LLVM.LLVM Git.Git -e
```

Then restart your shell so PATH updates take effect.

---

## 1. Install Rust

```powershell
# Download and run rustup-init
# Choose default options (stable toolchain)
rustup-init.exe

# Verify
rustc --version
cargo --version
```

Add Rust's `bin` directory to PATH if it isn't already:

```powershell
# In PowerShell profile ($PROFILE)
$env:PATH += ";$env:USERPROFILE\.cargo\bin"
```

---

## 2. Install Clang (LLVM)

```powershell
winget install LLVM.LLVM -e
```

Verify `clang` is on PATH:

```powershell
clang --version
```

If `clang` is not found, add the LLVM `bin` directory to PATH manually
(typically `C:\Program Files\LLVM\bin`).

---

## 3. Optional: Zig (for `zig cc` cross-compilation)

ZZ supports `zig cc` as an alternative C provider on Windows. Optional but
useful for cross-target builds:

```powershell
winget install Zig -e
zig version
```

---

## 4. Clone and build

```powershell
git clone <repo> zz
cd zz

# Build the compiler (debug)
cargo build -p zz_cli

# Install the `zz` binary
cargo install --path crates/zz_cli

# Verify
zz --version
zz run examples/hello.zz
```

---

## 5. Run tests

Fast loop (VM-only, recommended for daily work):

```powershell
.\scripts\test-fast.sh
```

Full CI-equivalent (slow; includes native legs and plugin_e2e):

```powershell
cargo test --all
```

Dual-engine parity (VM vs AOT):

```powershell
$env:ZZ_PARITY_VM_ONLY = "1"
cargo test -p zz_cli --test dual_engine_parity
```

Lint and format:

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
```

---

## 6. AOT (native) builds on Windows

ZZ's AOT backend emits C and compiles it with Clang (clang-cl on Windows).
The generated binaries link against the C runtime (`libzz_rt.a`), shipped
prebuilt for optimized host builds and otherwise cached or compiled from
source (`ZZ_RT_DIR` overrides the prebuilt archive directory).

```powershell
# Build and run natively
zz run --native main.zz

# Build a native binary
zz build --native main.zz
```

If Clang is not detected, set `ZZ_CC` to the clang-cl path:

```powershell
$env:ZZ_CC = "C:\Program Files\LLVM\bin\clang-cl.exe"
```

Or force a provider with `ZZ_CC_FORCE` (see CI workflow for values).

---

## 7. Environment variables

| Variable | Purpose | Default |
|----------|---------|---------|
| `ZZ_CC` | Path to clang/clang-cl | System `clang` |
| `ZZ_CC_FORCE` | Force a specific C provider | Not set |
| `ZZ_NATIVE_RT_DIR` | Path to native runtime directory | `~/.zz` |
| `ZZ_RT_DIR` | Path to prebuilt C runtime archive directory | Shipped `lib/` |
| `ZZ_HOME` | ZZ home directory (cache, tmp) | `~/.zz` |
| `ZZ_TMPDIR` | Temporary directory | `$ZZ_HOME/tmp` |
| `ZZ_JOBS` | Parallel build jobs | Number of CPUs |
| `ZZ_NO_COLOR` | Disable colored output | Not set |

Set them in your PowerShell profile (`$PROFILE`) for persistence:

```powershell
$env:ZZ_HOME = "$env:USERPROFILE\.zz"
```

---

## 8. Common issues

### `clang` not found

Ensure LLVM's `bin` directory is in PATH. Restart your shell after
installation. Or set `$env:ZZ_CC` explicitly.

### `cargo build --locked` fails

`Cargo.lock` is out of sync with `Cargo.toml`. Run:

```powershell
cargo metadata --format-version 1 > $null
cargo metadata --locked --format-version 1 > $null
```

### Native build fails with linker errors

Ensure the Windows SDK is installed (comes with Visual Studio Build Tools
or the LLVM installer). The ZZ C runtime links against `legacy_stdio_definitions.lib`
and other Windows system libs.

### `zz test` fails on path resolution

ZZ test resolves imports relative to the importing file only. Run from the
directory containing the test file, or use absolute paths.

### `ZZ_NATIVE_RT_DIR` needed for native builds outside a checkout

If you're using a prebuilt `zz` binary outside a source checkout, set
`ZZ_NATIVE_RT_DIR` to the directory containing `lib/zz_stdlib.h` and the
runtime archive.

---

## 9. Uninstall

```powershell
# Uninstall Rust
rustup self uninstall

# Remove ZZ home
Remove-Item -Recurse -Force $env:USERPROFILE\.zz

# Remove installed zz binary (if installed via cargo)
cargo uninstall zz_cli
```

---

## See also

- `compiler-workflow.md` — general build/test workflow (platform-agnostic)
- `releasing.md` — release process
- `docs/tooling/cli.md` — CLI reference
- `.github/workflows/cd-build-zip.yml` — Windows zip build configuration (CI)
