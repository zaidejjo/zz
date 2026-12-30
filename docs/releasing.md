# Releasing ZZ

The release process for the ZZ compiler. Releases are cut from `main` via
GitHub Actions and produce prebuilt binaries for all supported platforms.

---

## Versioning

ZZ follows [semver](https://semver.org/). The version lives in the workspace
`Cargo.toml`:

```toml
[workspace.package]
version = "0.5.0"
```

- **Major (X.0.0):** Breaking language or ABI changes
- **Minor (0.X.0):** New features, backwards-compatible
- **Patch (0.0.X):** Bug fixes only

`zz --version` prints the same version. `Cargo.lock` must be in sync with
`Cargo.toml` before tagging (the release workflow verifies this).

---

## Release branches and PRs

Per `AGENTS.md`:

1. Work happens on feature branches off `dev`
2. PRs target `dev`, not `main`
3. `main` advances only via `dev` → `main` PRs
4. A release is a `dev` → `main` PR that bumps the version

**Never push directly to `dev` or `main`.**

---

## Pre-release checklist

Before opening the `dev` → `main` release PR:

| # | Check | Command |
|---|-------|---------|
| 1 | Format clean | `cargo fmt --check` |
| 2 | Clippy clean | `cargo clippy --all-targets -- -D warnings` |
| 3 | Stdlib inventory drift | `cargo run -p zz_stdlib_meta --bin regen -- --check` |
| 4 | Tests (fast loop) | `./scripts/test-fast.sh` |
| 5 | Parity sweep | `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity` |
| 6 | Batch inventory | `cargo test -p zz_cli --test batched_parity` |
| 7 | Clean tree | `git status --porcelain` is empty |

All checks must pass locally before the PR is opened.

---

## Cutting the release

### Step 1: Bump the version

Edit `[workspace.package] version` in `Cargo.toml` from the current version to
the new release version (e.g. `0.4.0` → `0.5.0`).

Commit it:

```bash
git add Cargo.toml
git commit -m "chore(release): bump version to 0.5.0"
```

### Step 2: Sync Cargo.lock (if needed)

If the version bump makes `Cargo.lock` stale, regenerate:

```bash
cargo metadata --format-version 1 >/dev/null
cargo metadata --locked --format-version 1 >/dev/null
git add Cargo.lock
git commit -m "chore: sync Cargo.lock for 0.5.0"
```

### Step 3: Open the dev → main PR

Open a PR from `dev` to `main` titled `chore: release v0.5.0`. CI must be
green on the merge commit.

### Step 4: Release workflow cuts automatically

`.github/workflows/release.yml` triggers on CI success on `main` (or manual
dispatch). It:

1. Resolves the version from `Cargo.toml`
2. Skips if tag `vX.Y.Z` or the Release already exists
3. Syncs `Cargo.lock` (pushes to `main` or opens a lock-sync PR if blocked)
4. Builds 6 prebuilt zips in parallel:
   - `zz-X.Y.Z-linux-x86_64.zip`
   - `zz-X.Y.Z-linux-aarch64.zip`
   - `zz-X.Y.Z-macos-x86_64.zip`
   - `zz-X.Y.Z-macos-aarch64.zip`
   - `zz-X.Y.Z-windows-x86_64.zip`
   - `zz-X.Y.Z-windows-aarch64.zip`
5. Creates the tag `vX.Y.Z` and a GitHub Release with `SHA256SUMS`
6. Attaches all 6 zips in a single shot (never a half-ready Release)

The Release is created with `RELEASE_TOKEN` (a user PAT with Contents
read+write) when available, so downstream `docker-publish` and `aur-publish`
workflows fire via the `release: published` event. Without it, the Release
still cuts but downstream will not trigger.

### Step 5: Post-release

- Verify tag `vX.Y.Z` exists and the Release has all 6 zips + `SHA256SUMS`
- Confirm `docker-publish` and `aur-publish` fired (if `RELEASE_TOKEN` is set)
- Downstream pins follow the tag: `packaging/zz.version` (zcc) and AUR
- The website (`zz-lang.pages.dev`) snapshots `docs/` at the tag under
  `/vX.Y.Z/...` and keeps `/...` (latest) pointing at `dev`

---

## Idempotency

The release workflow is idempotent: if tag `vX.Y.Z` or its Release already
exists, it is a no-op. Re-running is safe.

---

## Troubleshooting

| Problem | Solution |
|---------|----------|
| `Cargo.lock` stale | Run `cargo metadata --format-version 1` then `cargo metadata --locked` |
| Lock-sync PR blocked by branch protection | The workflow opens `chore/sync-lock-vX.Y.Z`; merge it and the release cuts automatically |
| Downstream workflows didn't fire | Check that `RELEASE_TOKEN` secret is set with Contents read+write |
| Tag already exists | Workflow skips; no-op |
| Half-ready Release (missing zip) | Workflow refuses; all 6 zips must be present |

---

## See also

- `.github/workflows/release.yml` — the release workflow definition
- `.github/workflows/cd-build-zip.yml` — per-platform zip build
- `docs/_meta/VERSIONING.md` — docs versioning contract
- `docs/invariants.md` — invariants that must hold at release time
- `AGENTS.md` — repository-level conventions (branch rules, commit rules)
