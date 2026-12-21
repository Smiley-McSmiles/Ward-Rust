---
name: ward-rust-release
description: >-
  Use when bumping versions, running tests/clippy, packaging Linux distributions,
  or publishing a GitHub release for Ward-Rust (`Smiley-McSmiles/Ward-Rust`).
---

# Ward-Rust Release Workflow

1. **Determine next version**: Check `git tag -l --sort=-v:refname | head -n 10` and `gh release list --repo Smiley-McSmiles/Ward-Rust --limit 5`. Follow the existing increment pattern unless the user asks for a major/minor bump.
2. **Bump version & metadata**:
   - Update `[workspace.package].version` in `Cargo.toml`, `CHANGELOG.md`, `data/ward.1`, `README.md` badges, and metainfo release entry.
3. **Verify build, lint, tests & docs**:
   ```sh
   cargo test --workspace
   cargo clippy --workspace --all-targets
   cargo build --release -p ward-gtk
   groff -man -Tutf8 -ww data/ward.1 >/dev/null
   desktop-file-validate data/io.github.smiley_mcsmiles.Ward.desktop
   ```
4. **Package all distributions**:
   - Clear stale artifacts (`rm -rf dist/*`) and run `./package.sh`.
   - Ensure the Void package is self-contained (includes `install.sh` directly, not split across tarballs).
   - Rename the Arch package for readability: `ward-<version>-1-x86_64.pkg.tar.xz` -> `ward-<version>-1-Arch-x86_64.pkg.tar.xz` (and regenerate `dist/SHA256SUMS` after renaming).
5. **Commit, tag, and publish**:
   - Commit (using `-c user.name=... -c user.email=...` fallback from `git log -1 --format="%an|%ae"` if needed), create annotated tag `v<version>`, push `origin main v<version>`, and publish all `dist/` artifacts via `gh release create`.
