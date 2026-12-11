# AGENTS

Working rules for agents in this repository.

## Non-negotiables

1. **No `unsafe`.** `unsafe_code = "forbid"` is set in the workspace and in every
   crate root. Do not add `#[allow(unsafe_code)]`, `rustc` overrides, or a
   dependency that forces `unsafe` into noelle code. Dependencies may use
   `unsafe` internally; that is what `cargo geiger` distinguishes.
2. **Client input never panics.** A malformed packet is a `TdsError`; malformed
   SQL is an `ERROR` token. `unwrap`/`expect` are acceptable only for invariants
   the type system cannot express *and* where the value is server-generated.
3. **Never invent a SQL Server error number.** Grep the engine first. The
   numbers a SQL Server client maps (`2627`, `2601`, `547`, `515`, `8152`, `2628`,
   `1205`, `3903`, `50000`) are part of the compatibility contract.
4. **No SQL Server benchmark results.** The SQL Server licence forbids
   disclosing benchmark results without Microsoft's approval. Performance
   claims, docs and commit messages cite noelle's own timings only; never
   commit SQL Server timings, ratios against it or comparison charts.
5. **Do not bypass the gate.** Never add `#[ignore]`, `should_panic`,
   `--no-verify`, retries, or a raised timeout to make a check pass. Fix the
   cause or document the divergence in `docs/COMPATIBILITY.md`.

## Before a change

```bash
nix develop
just check          # fmt-check + clippy -D warnings + nextest + rustdoc
```

`just ci` additionally runs `cargo deny`, `cargo audit`, and `cargo machete`.

## Where things live

| Change | Crate |
| --- | --- |
| packet/token/type encoding | `crates/noelle-tds` |
| T-SQL grammar or semantics | `crates/noelle-engine` |
| listener, session loop, CLI, TLS | `crates/noelle` |
| shared value/type rules | `crates/noelle-types` |
| fuzz corpus and targets | `fuzz/` |

Add a unit test beside the code. Add a wire-level test when the change is
observable by a client (a type code, a token order, an error number). Prefer
`insta` snapshots for token streams and `proptest` for codecs: every new
`write_*` needs a round-trip property or a table test.

## Fidelity notes

- TDS `MAXLEN` is bytes for `varchar`/`varbinary` and bytes for `nvarchar`
  (2 × characters), except `(max)` which keeps the `0xFFFF` sentinel.
- `datetime` has 1/300-second resolution; round on encode and decode, never
  truncate silently.
- `ISNULL` returns the type of its first argument; `COALESCE` applies type
  precedence. Do not implement one in terms of the other.
- `SET NOCOUNT ON` suppresses `DONE` row counts, not result sets.
- Non-`N` strings use the collation code page (`cp1252` here), not UTF-8.

## Documentation

Update `docs/COMPATIBILITY.md` whenever a statement, function or type moves from
"not yet" to "supported". The roadmap is ordered by what unblocks the target
application, not by what is interesting.

## Scope

Do not add a general-purpose storage engine, a query optimiser, or a network
client. This is a test double for TDS/ T-SQL. Features outside
`docs/COMPATIBILITY.md`'s target column are out of scope unless a test needs
them.
