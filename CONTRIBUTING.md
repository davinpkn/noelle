# Contributing

Thanks for helping. The working rules for code changes are in
[`AGENTS.md`](AGENTS.md); they apply to people and agents alike. In short:

- Run `nix develop`, then `just check` (format, clippy, tests, docs) before
  sending a change. `just ci` adds `cargo deny`, `cargo audit` and
  `cargo machete`.
- No `unsafe`, no panics on client input, and no invented SQL Server error
  numbers.
- Update `docs/COMPATIBILITY.md` when a statement, function or type becomes
  supported.

## Performance claims

Cite noelle's own timings only. The SQL Server licence forbids disclosing
benchmark results without Microsoft's approval, so never commit SQL Server
timings, ratios against SQL Server or comparison charts, in code, docs or
commit messages.

## Trademarks

noelle is not affiliated with Microsoft. Use "SQL Server" only to describe
compatibility ("SQL Server-compatible", "speaks TDS 7.4"), never in a product,
package, image or repository name, and do not use Microsoft logos.

## License

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in noelle by you, as defined in the Apache-2.0 license, shall be
dual licensed under the MIT license and the Apache License, Version 2.0,
without any additional terms or conditions.
