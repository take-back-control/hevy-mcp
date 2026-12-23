# Security policy

## Supported versions

Only the newest tagged release receives security fixes. Run the newest image by
digest.

## Reporting a vulnerability

Do not open a public issue for a suspected vulnerability. Report it privately at
<https://github.com/take-back-control/hevy-mcp/security/advisories/new> with:

- the affected version or commit;
- the preconditions and the security impact;
- a minimal reproduction; and
- any suggested fix.

Do not include real API keys or workout data in a report.

## Scope

This policy covers the Rust service, the Docker image and the CI and release
definitions in this repository. The service takes the caller's Hevy API key as
a bearer on `/mcp`, forwards it to Hevy as `api-key`, and stores no key.

Protected assets are the caller's API key, the workout, routine and body
measurement data the account holds, and the separation between callers (the
template cache is keyed by a digest of each key).

Vulnerabilities in Hevy, an MCP client, a reverse proxy or the orchestrator
belong upstream.
