# AGENTS.md

Notes for coding agents working on gitidy.

## Verify

Run before you report a change:

    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test

## Build

There are no GitHub releases and no binary builds in CI. The build is local. See `README.md`, section Install.
Do not add a release workflow.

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
