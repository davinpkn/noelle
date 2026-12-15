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

## Finding engine hot paths

Run the release example from the workspace root. Each sample starts with a
fresh engine and session. The median of five samples includes parsing and
execution, excluding schema setup and TDS. The built-in cases check the result
on every run.

```bash
cargo build --release -p noelle --example profile
target/release/examples/profile                  # 20k-row tally, 1k catalog objects
target/release/examples/profile correlated       # 10k outer rows, NOT EXISTS
target/release/examples/profile schema.sql batch.sql
python3 tools/scale.py                          # 1k, 2k, 4k rows per input
python3 tools/scale.py --cases apply wide        # SELECT cases only
```

To compare revisions, save the first release example binary, then run
`python3 tools/scale.py --binary /path/to/saved/profile` on the same machine.
Compare medians at each size and how much time grows when row counts double.
The scale cases exercise these specific costs, not the complexity of arbitrary SQL:

| Operation | Structure and expected work |
| --- | --- |
| Next ID | `nextid` runs 100 MAX-plus-one inserts. For one numeric primary key the first lookup scans the table; subsequent lookups examine only appended rows until another mutation invalidates the cache. |
| Triggered append | `trigger` fires an audit insert per autocommitted row. Keyed inserts use row undo; a later operation needing a transaction snapshot reconstructs the original state from that undo. |
| Transactional append | `append` inserts one row per statement into a keyed table already holding the same number of rows. Validation precedes publication, avoiding a database snapshot and target copy per insert. |
| Correlated APPLY | The first equality reaches a quarter of the inner table. A statement-local two-column hash index narrows each probe to at most one row. The full predicate still runs on candidates. |
| Wide JOIN | Two joins project 1 KiB payloads. A simple column equality can use right-hand row positions directly, avoiding an intermediate copy and a second hash table. |
| Temporary table point UPDATE | `point` includes copying the input into a temporary table and 100 updates by integer primary key. With no other unique keys, hits reuse the key positions and replace one row. Key changes and unsupported predicates take the general path. |
| Joined UPDATE / DELETE | A statement-local position map or membership set replaces repeated target scans. Expected O(target + matches) for fixed-width keys, after the join. |
| MERGE | Qualified exact-numeric equality uses target buckets in physical order. Expected O(target + source + candidate pairs); other predicates fall back to pairwise evaluation. |
| Transaction replay | Batch changes use per-key slot queues and one stable compaction. Append-only batches skip the index. |
| PIVOT | The grouping map records first-seen order on insertion. Group discovery is expected O(rows); computing cells still depends on pivot width. |

Lock ordering, constraint checks, triggers and output materialization can add
work beyond these steps. Wall-clock comparisons should use the same CPU
allocation without concurrent builds.

For a breakdown, set `NOELLE_PROFILE` before starting the example or server.
The server needs info logging for `noelle_engine::executor::profile`. Profile
logs can contain statement literals; keep real workloads and logs local.

```bash
NOELLE_PROFILE=1 target/release/examples/profile correlated 2>profile.log
python3 tools/profile.py <profile.log
```

The summary ranks labels across requests by **inclusive** time. A statement
includes its operators, and `from` includes joins, so do not add the rows.
`rows=` is the phase cardinality per call. `peak_batch_ms` is the largest
single report for a label, possibly many invocations. The engine emits the
16 most expensive labels per request; totals exclude omitted labels. Statement
labels are truncated, so similar SQL may share a label. Unset `NOELLE_PROFILE`
when measuring wall time to exclude instrumentation and log output.

## Optional / future tooling

- Secret scanning can be added to `just ci` when needed.
- Runtime profiling crates (such as [`hotpath`](https://github.com/hotpath-rs/hotpath))
  belong behind an optional Cargo feature rather than default dependencies.
