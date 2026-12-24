# AGENTS.md

Notes for coding agents working on gitidy.

## Verify

Run before you report a change:

    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test

## Release

1. Bump `version` in `Cargo.toml`.
2. Commit the bump.
3. Tag `vX.Y.Z` (same version as `Cargo.toml`).
4. Push the tag. The workflow in `.github/workflows/release.yml` builds and publishes.

## Local binaries

Two binaries live in `~/.local/bin`:

- `gitidy_beta`: build under development. Use it to test features.
- `gitidy`: latest finished build. It matches the code that is on `main`.

During development, after each code change, update only the beta:

    cargo build --release
    install -m 755 target/release/gitidy ~/.local/bin/gitidy_beta

Do not touch `~/.local/bin/gitidy` during development.

After a push or merge to `main`, build from that `main` commit with a clean tree and update the latest:

    cargo build --release
    install -m 755 target/release/gitidy ~/.local/bin/gitidy
