set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Format the workspace and the Nix files.
fmt:
    cargo fmt --all
    nixpkgs-fmt flake.nix

# Fail if formatting is off (CI entry point).
fmt-check:
    cargo fmt --all --check
    nixpkgs-fmt --check flake.nix

# Clippy with the workspace's deny-warnings policy.
lint:
    cargo clippy --workspace --all-targets --all-features -- -D warnings

# Unit, property, and wire tests.
test:
    cargo nextest run --workspace --all-features

# Documentation builds without warnings (broken intra-doc links).
docs:
    RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps

# Everything that must be green before a commit.
check: fmt-check lint test docs

# Licenses, advisories, bans, sources.
deny:
    cargo deny check

audit:
    cargo audit

# Unused dependencies.
machete:
    cargo machete

# Unsafe census. The noelle crates must report zero unsafe expressions;
# dependency numbers are informational.
geiger:
    cd crates/noelle && cargo geiger --all-features

# Line and branch coverage (requires llvm-tools-preview, see rust-toolchain.toml).
coverage:
    cargo llvm-cov nextest --workspace --all-features --lcov --output-path coverage/lcov.info
    cargo llvm-cov report --summary-only

# Binary size attribution.
bloat:
    cargo bloat --release --crates

# Mutation testing (slow; run before a release).
mutants:
    cargo mutants --workspace --in-place=false

# Short fuzz run for each target. The nightly toolchain is wired up by the
# devshell's `fuzz` command; `just` calls cargo-fuzz directly with it.
fuzz:
    for target in tds_message prelogin login7 sql_batch; do \
      PATH="$$NOELLE_NIGHTLY_BIN:$$PATH" cargo fuzz run "$$target" -- -max_total_time=60; \
    done

# Full check plus supply-chain checks.
ci: check deny audit machete

# Start the simulator on the default port with debug logs.
serve:
    cargo run -p noelle -- serve

# Show the negotiated protocol/tooling self-check.
doctor:
    cargo run -p noelle -- doctor
