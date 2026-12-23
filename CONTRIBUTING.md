# Contributing

Issues and pull requests are welcome at <https://github.com/take-back-control/hevy-mcp>.

The minimum Rust version is 1.93; CI tests with 1.93.0 and runs fmt and
clippy with 1.98.0. Before submitting:

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-features --locked
cargo deny check
```

- Add a regression test for every bug fix.
- Keep environment-specific values in configuration.
- Never commit tokens, personal data or real addresses; use `example.com` or `example.org`.
- Use conventional commits, such as `fix(auth): reject an expired token`.

Report vulnerabilities privately; see [SECURITY.md](SECURITY.md).
