# Tooling

Everything is available from the devshell; nothing needs a global install.

```bash
nix develop          # or `direnv allow` with direnv + nix-direnv
just --list
```

## Requested tools and where they are configured

| Tool | How it is used | Configuration |
| --- | --- | --- |
| `clippy` | `just lint` → `cargo clippy --workspace --all-targets --all-features -- -D warnings` | `clippy.toml`, workspace lints |
| `rustfmt` | `just fmt` / `just fmt-check` | `rustfmt.toml` |
| `cargo-deny` | `just deny` → `cargo deny check` | `deny.toml` (licenses, advisories, bans, sources) |
| `cargo-audit` | `just audit` | RustSec advisory DB |
| `cargo-machete` | `just machete` | unused dependencies |
| `cargo-geiger` | `just geiger`; CI fails if a noelle crate reports an unsafe expression | `#![forbid(unsafe_code)]` |
| `proptest` | codec and value round-trips | dev-dependency in `noelle-types` and `noelle-tds` |
| `cargo-nextest` | `just test` → `cargo nextest run` | `.config/nextest.toml` |
| `cargo-fuzz` | `just fuzz` → 60 s per target | `fuzz/` (4 targets) |
| `cargo-mutants` | `just mutants` | `mutants.toml` |
| `cargo-llvm-cov` | `just coverage` | `coverage/lcov.info` |
| `cargo-bloat` | `just bloat` | release binary |
| `just` | task runner | `justfile` |
| `nixpkgs-fmt` | `just fmt` | `flake.nix` |

`flake.nix` pins `rust-overlay` (stable from `rust-toolchain.toml`) plus a
nightly toolchain exposed as `NOELLE_NIGHTLY_BIN`; only `cargo fuzz` uses
nightly.

## Commands

```bash
just check      # fmt-check + clippy -D warnings + nextest + rustdoc
just ci         # check + deny + audit + machete
just test
just coverage
just mutants
just fuzz
just serve      # cargo run -p noelle -- serve
just doctor
```

The end-to-end client harness lives outside cargo:

```bash
cargo run -p noelle -- serve --port 1433 &
NOELLE_PORT=1433 node tests/interop/run.js
```

## No-unsafe policy

- `unsafe_code = "forbid"` in `[workspace.lints.rust]` and
  `#![forbid(unsafe_code)]` in every crate root.
- CI runs `cargo geiger --output-format Json` and fails when any package whose
  id starts with `noelle` reports a non-zero unsafe-expression count.
- Dependency `unsafe` is allowed and reported separately; the policy is about
  code this repository owns.
- Do not silence it with `#[allow(unsafe_code)]`, `RUSTFLAGS`, or a crate-level
  override. If a dependency forces unsafe into our code, replace the dependency.

## Fuzz targets

| Target | Input | Invariant |
| --- | --- | --- |
| `tds_message` | arbitrary bytes | header parse never panics; framing round-trips |
| `prelogin` | arbitrary bytes | option parser is total |
| `login7` | arbitrary bytes | offset/length parser is total |
| `sql_batch` | UTF-8 text | the engine returns a result or a SQL error, never panics |

## Optional / future tooling

- Secret scanning can be added to `just ci` when needed.
- Runtime profiling crates (such as [`hotpath`](https://github.com/hotpath-rs/hotpath))
  belong behind an optional Cargo feature rather than default dependencies.
