# hevy-mcp

Rust (`axum` + `rmcp`) streamable-HTTP MCP server for the official Hevy REST
API. Do not wrap, vendor or depend on third-party Hevy MCP servers or client
crates. Keep the client in `src/hevy_client.rs` thin.

Open work goes in GitHub issues, not in a file.

## Auth contract

- Connector auth is `Authorization: Bearer <Hevy API key>`, forwarded to Hevy
  as the `api-key` header. The key is request-scoped: never read one from the
  environment, and never log it or the Authorization header.
- Bearer only. Do not serve RFC 9728 metadata. Unauthenticated `/mcp` answers
  `401`, OAuth and OIDC discovery paths answer `404`, both without
  `WWW-Authenticate`.
- The public origin comes from `HEVY_MCP_ALLOWED_HOSTS`. Never put a real one
  in the source or the documentation.

## Hevy backend

- Writes execute immediately. There is no dry run.
- Workout and routine writes need an `exercise_template_id` from the template
  tools. Never invent IDs.
- Hevy has no search endpoint; template search filters the list endpoint
  locally.
- Reads and writes have separate rate-limit quotas.
- Use reqwest with rustls only.

## Verification

After every change run:

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-features --locked
cargo deny check
```

Keep the tests for `/health`, the auth contract above, and the wiremock tests
for the `api-key` header, pagination query names, workouts and user info.

## Toolchains

- The code builds and is tested on Rust 1.93 (`rust-version` and the
  `Dockerfile` builder). fmt and clippy run on 1.98.0.
- Clippy 1.97 and older fail because `src/mcp.rs` allows
  `clippy::unused_async_trait_impl`, a lint they do not know. The lint fires on
  code that rmcp's `#[tool_handler]` generates, so the attribute has to stay.
- Newer clippy releases add lints that fire on unchanged code. Pin an exact
  version in CI, never `stable`.

## Known pitfalls

- **`HEVY_MCP_ALLOWED_HOSTS` must be set on a public deployment.** The default
  is loopback only and rmcp answers `403` to any other `Host`, while `/health`
  still answers `200`. The variable replaces the default list. The bearer check
  runs first, so a probe without a bearer gets `401` either way. Any non-empty
  bearer works, because `initialize` never calls Hevy:

      curl -o /dev/null -w '%{http_code}' -X POST https://<origin>/mcp \
        -H 'Authorization: Bearer probe' \
        -H 'Content-Type: application/json' \
        -H 'Accept: application/json, text/event-stream' \
        -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"probe","version":"0"}}}'

  `200` means the origin is on the list, `403` that it is not. Test a wrong
  `Host` against port 3000 directly; a reverse proxy may route it elsewhere.
- **`audit::class_for_code` is the only mapping from error code to class.** The
  audit event's `outcome` and `error_class` and the client's `data.class` all
  come from it, so they cannot disagree.
- **Do not report a 403 from Hevy as a rejected key.** Hevy's API description
  uses it for plan limits. Pass Hevy's message on instead.
- **rmcp checks arguments before the tool body runs.** A tool body cannot log or
  count a refused call; `call_tool` in `src/mcp.rs` does.
- **A rate limit must never look like an empty read.** Test this through
  `/mcp`, not on the error constructor.
- **Do not add a retry.** It would hide how often the first read fails.
- **Upstream error text:** expose only the bounded, key-redacted JSON message,
  never a raw body. Strip control characters before redacting, or stripping
  can put a split key back together.
- **Template cache:** store only complete lists, keyed by the full SHA-256 of
  the API key, with a size limit and expiry. Creating a template drops that
  key's list, and the generation check stops a fetch already in flight from
  storing an old one.

## CI and releases

- Pin every action by full commit SHA.
- Require the `cargo` check in branch protection, not `container`: `container`
  is skipped when `cargo` fails, and GitHub counts a skipped check as passing.
- Check both RustSec (`cargo deny check`) and OSV against the lockfile; they do
  not list the same advisories.
- Releases publish only from a `vX.Y.Z` tag on `main` that matches the Cargo
  version. The workflow builds one OCI archive, scans it and publishes those
  bytes by digest with all attestations. Do not rebuild after the scan.
- When changing the runtime base image, check its package versions, scan the
  finished image and test a non-root, read-only start.
