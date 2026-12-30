# Release pipeline (`packaging/release`)

`publish.sh <version>` snapshots one exact commit into `ghost-<version>.tar.gz` and publishes a GitHub release on `ferdousbhai/ghost` for Omarchy's package feed (`omacom/omarchy-pkgs` `pkgbuilds/ghost`). One archive holds `ghostd`, `ghost`, and `ghost-bar` together so a package never mixes versions.

## Cutting a release

Releases are cut locally (never in CI), only on the owner's go:

```sh
packaging/release/publish.sh 0.21.0 --dry-run   # bump, verify, test makepkg; no push/tag
packaging/release/publish.sh 0.21.0             # bump, push (runs gate), tag, publish
```

What `publish.sh` does:
1. Bumps root `Cargo.toml` version and commits `release: <version>` (even on `--dry-run`).
2. Pushes `main` (triggering `.githooks/verify` via pre-push hook).
3. Builds `ghost-<version>.tar.gz` via `git archive`, writes `SHA256SUMS`, renders `ghost-recipe.tar.gz` via `render-arch-package.sh`, builds and checks the Arch package locally with `makepkg`, tags `v<version>`, and uploads `ghost-<version>.tar.gz`, `SHA256SUMS`, `ghost-recipe.tar.gz`, `install.sh`, and `omarchy-install-ai-ghost`.
4. Waits for the release commit's `Native packages` run and attaches its `ghost-macos-arm64.tar.gz` and `ghost.rb` (`attach-macos.sh <version>`, safe to run again). Until then `install.sh` finds no Mac app in the release.

**`install.sh` pin gotcha**: `test-install-script.sh` and `publish.sh` enforce that [docs/getting-started.md](../../docs/getting-started.md#1-install-the-package) downloads `install.sh` by exact release version and checks its SHA-256 (never piped to bash). If `install.sh` changed since the last release, update the version and SHA-256 in `docs/getting-started.md` right before running `publish.sh`.

## Omarchy feed and CI

- `omacom/omarchy-pkgs` `.omarchy/package.json` polls GitHub tags every 6 h (latest tag only; intermediate tags skipped), rewrites only `pkgver` and checksums, and promotes `edge -> rc -> stable`.
- `Native packages` CI builds and tests the rendered recipe in clean x86_64 and aarch64 Arch roots on every `main` push (`sudo packaging/arch/arch-run.sh packaging/arch/build-native.sh`).
- `packaging/check.sh` is invoked via the legacy path `packaging/arch/test-check-dependencies.sh` so one upstream recipe checks 0.13.0 and newer releases alike.
- Build artifacts go to git-ignored `out/` and `work/`.

## After publishing

Nothing is pushed to `omarchy-pkgs` automatically; its 6-hour sync picks up the tag. Meanwhile, the release `install.sh` installs from Omarchy's repo if current or builds `ghost-recipe.tar.gz` locally via `makepkg` (never a second repo, so `omarchy update` stays authoritative).

Two things never follow a tag automatically:
- **Recipe changes** (dependencies, install messages, feed): open a PR to `omarchy-pkgs` rendered from [`../omarchy/`](../omarchy/).
- **Checkout installs**: pull, rebuild, and restart manually ([docs/self-maintenance.md](../../docs/self-maintenance.md)).
