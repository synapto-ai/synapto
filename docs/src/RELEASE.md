# Release Process

This document defines the release workflow for the `synapto` workspace. Task definitions live in `justfile`; run `just` from the workspace root to list all available tasks.

## Prerequisites

Before starting a release, confirm the following tools and configuration are ready:

1. **Task runner and release tools:**
   - [`just`](https://github.com/casey/just)
   - [`release-plz`](https://github.com/release-plz/release-plz) (calculates and applies version bumps according to `release-plz.toml`)
   - [`cargo-release`](https://github.com/crate-ci/cargo-release) (packages, publishes, tags, and pushes according to `release.toml`)

2. **Crates.io authentication:**
   Authenticate Cargo with a crates.io API token:
   ```bash
   cargo login
   ```

3. **Git state and commit signing:**
   - Start from a clean working tree on `main`, synced with `origin`.
   - Configure git commit signing, because `just release` passes `--sign-commit`.

## Release Steps

The workspace uses a two-stage release process: `just update` bumps crate versions locally, and `just release` publishes unpublished versions after those bumps are committed.

### 1. Calculate and Apply Version Bumps

Run:

```bash
just update
```

This task runs `pre-release-check` and then executes `release-plz update`. It inspects changes since the last published versions and updates `Cargo.toml` and `Cargo.lock` locally, keeping the `synapto-core` version group in `release-plz.toml` synchronized. It does not commit, tag, or publish.

### 2. Review and Commit Version Bumps

Inspect the modified `Cargo.toml` and `Cargo.lock` files, then commit them with DCO sign-off:

```bash
git add -u
git commit -s -m "Bump workspace and crate versions"
```

`cargo-release` requires a clean git working tree, so you must commit the version bumps before running `just release`.

### 3. Dry-Run the Release

Run `just release` without `--execute` to preview the release plan:

```bash
just release
```

This runs `cargo release --unpublished --sign-commit` in dry-run mode. Confirm that only the newly bumped crates are selected and that verification succeeds. (If no crate has an unpublished version bump, `cargo release --unpublished` exits with `error: no packages selected`.)

### 4. Execute the Release

Publish the crates, create git tags, and push to `origin`:

```bash
just release --execute
```

### 5. Post-Release Verification

Verify the new git tags in the repository and confirm the updated crate versions on crates.io.
