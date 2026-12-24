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

## Local test

After a code change, copy the release binary for local tests:

    cargo build --release
    cp target/release/gitidy ~/.local/bin/gitidy_beta
