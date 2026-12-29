# hevy-mcp

Connects an AI assistant to a Hevy workout account, using the caller's own Hevy API key on
each request.

Part of [Take Back Control](https://github.com/take-back-control): self-hosted MCP servers
for services you run or own.

## What it can do

| Tool | Access | What it does |
|---|---|---|
| `whoami` | read | The Hevy user profile for the request's API key. |
| `list_workouts` | read | Workouts, up to 10 per page. |
| `get_workout` | read | One workout by id. |
| `create_workout` | write · additive | Create a workout. |
| `update_workout` | write · destructive | Replace a workout by id. |
| `rename_workout` | write · destructive | Change only the title or description of a workout. |
| `update_set` | write · destructive | Correct one set of a workout. |
| `add_workout_picture` | write · additive | Add a picture to a workout, up to 3 per workout. |
| `count_workouts` | read | Number of workouts on the account. |
| `list_workout_events` | read | Workout update and delete events, optionally since an ISO 8601 instant. |
| `list_routines` | read | Routines. |
| `get_routine` | read | One routine by id. |
| `create_routine` | write · additive | Create a routine. |
| `update_routine` | write · destructive | Replace a routine by id. |
| `list_exercise_templates` | read | Exercise templates available to the account. |
| `search_exercise_templates` | read | Search templates by title, muscle group or equipment. |
| `get_exercise_template` | read | One exercise template by id. |
| `create_exercise_template` | write · additive | Create a custom exercise template. |
| `list_routine_folders` | read | Routine folders. |
| `get_routine_folder` | read | One routine folder by id. |
| `create_routine_folder` | write · additive | Create a routine folder. |
| `list_pinned_notes` | read | Notes pinned to exercises. |
| `create_pinned_note` | write · additive | Pin a note to an exercise. |
| `update_pinned_note` | write · destructive | Replace the text of a pinned note. |
| `delete_pinned_note` | write · destructive | Delete a pinned note. |
| `get_exercise_history` | read | History for one exercise template, grouped by workout, optionally between two dates. |
| `list_body_measurements` | read | Body measurements. |
| `get_body_measurement` | read | The body measurement for one `YYYY-MM-DD` date. |
| `create_body_measurement` | write · additive | Create a body measurement for a date. |
| `update_body_measurement` | write · destructive | Change the body measurement for a date. |
| `set_body_picture` | write · destructive | Set the progress picture of a body measurement. |

*Access* comes from each tool's MCP annotations (`readOnlyHint`, `destructiveHint`,
`idempotentHint`, `openWorldHint`). Clients use them to decide what to confirm with you
first.

`update_workout` and `update_routine` replace the whole record: fields you leave out become null in Hevy. `update_body_measurement` keeps them.
Workout, routine and measurement writes refuse unknown fields, so remove extras such as `id`
and `index` from a record you read before sending it back. `distance_meters` takes whole
meters, so round a fractional value. If a record has `supersets_id`,
send its value as `superset_id`; leaving it out ungroups the superset.

Workout and routine writes need `exercise_template_id` values from the template tools.
Workout set types are `warmup`, `normal`, `failure` or `dropset`. RPE is null or one of `6`,
`7`, `7.5`, `8`, `8.5`, `9`, `9.5`, `10`.

`search_exercise_templates` reads Hevy's paginated template list and filters it locally.
Complete lists are cached for five minutes per API key (keyed by a SHA-256 digest, at most
16 entries of at most 2 MiB each). Errors and partial lists are never cached, and creating a
template clears that key's list. Changes made elsewhere can take up to five minutes to show in a
search.

Failures from Hevy and rate limits are JSON-RPC errors, never empty results. Match
`error.data.class`: `rate_limited` (the server's quota or Hevy's HTTP 429), `unauthorized`,
`not_found`, `conflict` or `upstream` (any other failure, including an unreachable Hevy and
the HTTP 403 for a reached plan limit, such as the number of routines).
`data.status` holds the HTTP status of an `upstream` error answered by Hevy, and
`data.upstream_message` Hevy's own message if it sent one (at most 512 characters, controls
stripped, the key redacted). Invalid arguments return `-32602` or a result with
`isError: true`, without a class. Errors are not retried.

## Quick start

To try it on your own machine:

```sh
docker run --rm --platform linux/amd64 -p 127.0.0.1:3000:3000 \
  ghcr.io/take-back-control/hevy-mcp:latest
```

The image is built for `linux/amd64` only. On an ARM machine, such as an Apple silicon Mac,
it needs `--platform linux/amd64` and a Docker that can emulate amd64.

Then add `http://localhost:3000/mcp` as an MCP server in a client on the same machine.

To serve it under a public name:

```sh
docker run --rm --platform linux/amd64 -p 3000:3000 \
  -e HEVY_MCP_ALLOWED_HOSTS=hevy-mcp.example.org \
  ghcr.io/take-back-control/hevy-mcp:latest
```

The server speaks plain HTTP. Put an HTTPS reverse proxy in front that forwards to port 3000
and keeps the `Host` header, then add `https://<your-host>/mcp` as a remote MCP server in
your client. [`.env.example`](.env.example) lists every variable for use with `--env-file`.

Clients that support [MCP Apps](https://modelcontextprotocol.io/extensions/apps/overview)
show workouts, exercise history and body measurements. The view is a
static page that can load only pictures from Hevy's store; other clients get the same result as text.

## Connecting a client

| Client | How |
|---|---|
| Claude (web, desktop, mobile) | Customize → Connectors → Add → Add custom connector → `https://<your-host>/mcp`, sign-in method "API key", sent as `Authorization: Bearer`. On a Team or Enterprise plan everyone who uses the connector shares the one key you enter, and so one Hevy account |
| Claude Code | `claude mcp add --transport http hevy https://<your-host>/mcp --header "Authorization: Bearer <Hevy API key>"` |
| Other | Any client that speaks MCP Streamable HTTP and can send a static bearer |

The server does not offer OAuth to clients, so clients that only support OAuth connectors
cannot use it.

## Authentication

The client sends its Hevy API key as a bearer:

```http
Authorization: Bearer <Hevy API key>
```

The server forwards that value to Hevy as the `api-key` header. It holds no Hevy key of its
own and stores none. A missing or non-Bearer `Authorization` on `/mcp` gets `401` with no
`WWW-Authenticate` header. OAuth and OIDC discovery paths answer `404`.

## Configuration

| Variable | Required | Default | Meaning |
|---|---|---|---|
| `HEVY_MCP_ALLOWED_HOSTS` | yes, for a public host | `localhost,127.0.0.1,::1` | `Host` values `/mcp` accepts; others get `403`. The start page shows the first public one. |
| `HEVY_MCP_ALLOWED_ORIGINS` | no | see below | Browser `Origin` values `/mcp` accepts (`scheme://host[:port]` or `null`). |
| `HEVY_MCP_HEVY_BASE_URL` | no | `https://api.hevyapp.com` | Hevy API base URL. |
| `HEVY_MCP_READ_ONLY` | no | `false` | `true` offers only the tools that change nothing |
| `HEVY_MCP_TOOLS` | no | all | Comma-separated tools to offer; `*` stands for any text, as in `list_*` |
| `HEVY_MCP_DISABLED_TOOLS` | no | none | Comma-separated tools to switch off, also with `*`. Wins over the two settings above. A name that matches no tool stops startup |
| `HEVY_MCP_BIND_ADDR` | no | `0.0.0.0:3000` | Listener for `/mcp` and `/health`. |
| `HEVY_MCP_METRICS_BIND_ADDR` | no | `127.0.0.1:9090`, or `$POD_IP:9090` | Listener for `/metrics`. |
| `POD_IP` | no | — | Used for the metrics listener when `HEVY_MCP_METRICS_BIND_ADDR` is unset. |
| `HEVY_MCP_RATE_LIMIT_READS_PER_MIN` | no | `60` | Read tool calls allowed per minute. |
| `HEVY_MCP_RATE_LIMIT_WRITES_PER_MIN` | no | `30` | Write tool calls allowed per minute. |
| `HEVY_MCP_LOG_FORMAT` | no | compact text | `json` for JSON log lines. |
| `RUST_LOG` | no | `hevy_mcp=info,tower_http=info,axum=info,rmcp=info,rmcp::service=error,info` | Log filter. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | no | — (off) | OTLP endpoint for traces. |

A tool that is switched off is missing from the list and refused when called.

To check your settings without starting the server:

```sh
docker run --rm --platform linux/amd64 --env-file .env ghcr.io/take-back-control/hevy-mcp:latest --check-config
```

When `HEVY_MCP_ALLOWED_ORIGINS` is unset, the allowed origins are `https://` plus each
non-loopback entry of `HEVY_MCP_ALLOWED_HOSTS`, and `http`/`https` loopback on any port.

With the default host list, a server on a public name rejects every real request with `403`
while `/health` still answers `200`.

## Security

- **Transport:** stateless Streamable HTTP: no sessions, only `POST`. `Host` and `Origin` are checked against allow-lists
  (`HEVY_MCP_ALLOWED_HOSTS`, `HEVY_MCP_ALLOWED_ORIGINS`); requests without `Origin`
  (non-browser clients) are accepted.
- **Credentials:** the Hevy key is request-scoped. It is never stored, and Debug output
  redacts it. The template cache is keyed by a digest of the key, not the key.
- **Logging:** one line per tool call with the tool name, record id or date, a short hash of
  the key, outcome and duration. A call refused for its arguments is logged without the id.
  Requests without a bearer log method, status and a reason. Never tokens, query strings,
  request bodies or message contents. Do not run with `RUST_LOG=debug` in production: the MCP SDK (rmcp) logs full tool results, which here
  include workouts and body measurements, at debug level. Keep `rmcp::service=error` in a
  custom `RUST_LOG`: rmcp logs tool errors, which can quote Hevy's message, as warnings.
- **Image:** distroless, non-root, digest-pinned base; every release image is scanned with
  Trivy before it is published.
- Report vulnerabilities privately: see [SECURITY.md](SECURITY.md).

## Operations

Health: `GET /health` answers JSON with `status`, `name` and `version`, without
authentication. It does not prove that a Hevy key can read data.

Metrics: Prometheus text at `/metrics` on `HEVY_MCP_METRICS_BIND_ADDR`
(`hevy_mcp_tool_calls_total`, `hevy_mcp_tool_latency_seconds`).

## Compatibility

| | |
|---|---|
| MCP protocol | 2024-11-05 to 2025-11-25, negotiated via `initialize`, and 2026-07-28 with `server/discover`. |
| SDK | rmcp 3 |
| Rust | 1.93 (MSRV) |

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --all-features --locked
cargo deny check
```

## License

MIT — © 2026 Julian Lindner, as in [LICENSE](LICENSE).
