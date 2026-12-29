//! hevy-mcp: first-party streamable-HTTP MCP server for Hevy.
//!
//! Each MCP request carries a Hevy API key as its bearer token. Tool calls
//! forward that request-scoped value to the official Hevy REST API.

mod answer;
mod audit;
mod auth;
mod config;
mod hevy_client;
mod mcp;
mod metrics;
mod missing;
mod rate_limit;
mod start_page;
mod telemetry;
mod tool_access;
mod upstream;
mod views;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{any, get};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};

use crate::auth::bearer_auth;
use crate::config::Config;
use crate::hevy_client::HevyClient;
use crate::mcp::HevyMcpService;
use crate::rate_limit::Limiter;

/// Applies to every route. Lower than rmcp's own limit of 4 MiB.
const MAX_REQUEST_BYTES: usize = 2 * 1024 * 1024;

/// Below the 10 seconds `docker stop` waits before it kills the process.
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(8);

/// Fits between [`SHUTDOWN_DRAIN`] and that kill.
const TRACE_FLUSH: Duration = Duration::from_secs(1);

/// `rmcp::service` logs the full text of tool errors at WARN, which includes
/// Hevy's own message.
const DEFAULT_LOG_FILTER: &str =
    "hevy_mcp=info,tower_http=info,axum=info,rmcp=info,rmcp::service=error,info";

#[tokio::main]
async fn main() -> Result<()> {
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("--check-config") => return check_config(),
        Some(other) => anyhow::bail!("unknown option {other}; the only one is --check-config"),
    }
    let tracer_provider = init_tracing();
    metrics::init();
    let config = Config::from_env()?;
    let bind_addr = config.bind_addr;
    let metrics_bind_addr = config.metrics_bind_addr;
    let app = build_app(config)?;

    let listener = listen(bind_addr, config::ENV_BIND_ADDR).await?;
    info!(%bind_addr, "hevy-mcp listening (public)");

    let metrics_listener = listen(metrics_bind_addr, config::ENV_METRICS_BIND_ADDR).await?;
    info!(%metrics_bind_addr, "hevy-mcp metrics listening (internal)");
    let result = serve(listener, app, metrics_listener).await;
    if let Some(provider) = tracer_provider
        && let Err(error) = provider.shutdown_with_timeout(TRACE_FLUSH)
    {
        warn!(%error, "could not export the last traces");
    }
    result
}

/// Opens the port. The error names the address and the setting it comes from.
async fn listen(address: std::net::SocketAddr, setting: &str) -> Result<TcpListener> {
    TcpListener::bind(address)
        .await
        .with_context(|| format!("cannot listen on {address} ({setting})"))
}

/// Reads all settings, prints what they lead to and exits. Contacts nobody.
#[allow(clippy::print_stdout)]
fn check_config() -> Result<()> {
    let config = Config::from_env()?;
    let tools = HevyMcpService::router(&config.tool_access)?.list_all();
    // Also finds mistakes that only show when the parts are put together.
    drop(build_app(config.clone())?);
    println!("Settings are valid.");
    let names = std::env::vars_os().filter_map(|(name, _)| name.into_string().ok());
    for name in config::unknown_settings(names) {
        println!("Unknown setting, ignored: {name}");
    }
    println!("Address:    {}", config.public_address());
    println!("Hevy:       {}", config.hevy_base_url);
    println!("Tools ({}):", tools.len());
    for tool in tools {
        let reads = tool.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true);
        println!(
            "  {} ({})",
            tool.name,
            if reads { "reads" } else { "changes data" }
        );
    }
    Ok(())
}

/// Serves until SIGTERM or SIGINT, then lets running requests finish for up
/// to [`SHUTDOWN_DRAIN`].
async fn serve(listener: TcpListener, app: Router, metrics_listener: TcpListener) -> Result<()> {
    let metrics_app = Router::new().route("/metrics", get(metrics::metrics_handler));
    tokio::select! {
        result = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()) => result?,
        // No graceful shutdown here: an idle metrics server would drain at
        // once and end the select while tool calls are still running.
        result = axum::serve(metrics_listener, metrics_app) => result?,
        // A stalled client must not hold the process.
        () = async {
            shutdown_signal().await;
            tokio::time::sleep(SHUTDOWN_DRAIN).await;
        } => {}
    }
    Ok(())
}

fn build_app(config: Config) -> Result<Router> {
    let hevy = HevyClient::new(&config.hevy_base_url).context("invalid HEVY_MCP_HEVY_BASE_URL")?;
    let limiter = Arc::new(
        Limiter::new(
            config.rate_limit_reads_per_min,
            config.rate_limit_writes_per_min,
        )
        .ok_or_else(|| anyhow::anyhow!("rate-limit quotas must be greater than zero"))?,
    );
    let tools = Arc::new(HevyMcpService::router(&config.tool_access)?);
    Ok(build_router(config, hevy, limiter, tools))
}

fn build_router(
    config: Config,
    hevy: HevyClient,
    limiter: Arc<Limiter>,
    tools: Arc<ToolRouter<HevyMcpService>>,
) -> Router {
    let allowed_origins = config.mcp_allowed_origins();
    let start_page = start_page::StartPage::new(&config.public_address());
    let mcp_service = StreamableHttpService::new(
        move || {
            Ok(HevyMcpService::new(
                hevy.clone(),
                Arc::clone(&limiter),
                Arc::clone(&tools),
            ))
        },
        Arc::new(NeverSessionManager::default()),
        // The key comes with every request, so there is no session to keep.
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_allowed_hosts(config.allowed_hosts)
            .with_allowed_origins(allowed_origins),
    );

    // Bearer auth must stay nested under /mcp. In axum 0.7 a `.layer()` on a
    // merged router becomes a catch-all, so unknown paths (including OAuth
    // well-known discovery) would 401 and Cursor would treat this as OAuth.
    let mcp_routes = Router::new()
        .fallback_service(mcp_service)
        .layer(middleware::from_fn(bearer_auth));

    Router::new()
        .route(
            "/",
            get(start_page::show).with_state(start_page),
        )
        .route("/health", get(health))
        .route(
            "/.well-known/oauth-authorization-server",
            any(oauth_probe_not_found),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            any(oauth_probe_not_found),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            any(oauth_probe_not_found),
        )
        .route(
            "/.well-known/openid-configuration",
            any(oauth_probe_not_found),
        )
        .route("/oauth-protected-resource/mcp", any(oauth_probe_not_found))
        .route("/openid-configuration", any(oauth_probe_not_found))
        .nest("/mcp", mcp_routes)
        .layer(RequestBodyLimitLayer::new(MAX_REQUEST_BYTES))
        // Method and path only: never the query string or a header.
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request<Body>| {
                tracing::debug_span!(
                    "request",
                    method = %request.method(),
                    path = %request.uri().path(),
                )
            }),
        )
}

async fn oauth_probe_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

async fn health() -> impl IntoResponse {
    axum::Json(serde_json::json!({
        "status": "ok",
        "name": env!("CARGO_PKG_NAME"),
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

fn init_tracing() -> Option<opentelemetry_sdk::trace::SdkTracerProvider> {
    use tracing_subscriber::{EnvFilter, fmt, prelude::*};

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_FILTER));
    let (otel_layer, tracer_provider) = telemetry::try_build_otel_layer().unzip();
    let json_layer = std::env::var(config::ENV_LOG_FORMAT).as_deref() == Ok("json");
    let registry = tracing_subscriber::registry()
        .with(env_filter)
        .with(otel_layer);
    if json_layer {
        registry.with(fmt::layer().json()).init();
    } else {
        registry.with(fmt::layer().compact()).init();
    }
    tracer_provider
}

#[allow(clippy::expect_used)]
async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler at startup");
    let mut sigint = signal(SignalKind::interrupt()).expect("install SIGINT handler at startup");
    tokio::select! {
        _ = sigterm.recv() => info!("received SIGTERM"),
        _ = sigint.recv() => info!("received SIGINT"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::net::SocketAddr;

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use tower::ServiceExt;
    use wiremock::matchers::{header as wiremock_header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn test_config(hevy_base_url: &str) -> Config {
        Config::new(hevy_base_url, SocketAddr::from(([0, 0, 0, 0], 3000)))
    }

    fn router(hevy_base_url: &str) -> Router {
        build(test_config(hevy_base_url))
    }

    /// A router whose `allowed_hosts` came from configuration rather than the
    /// loopback default, as with `HEVY_MCP_ALLOWED_HOSTS`.
    fn router_with_hosts(hevy_base_url: &str, hosts: &[&str]) -> Router {
        let mut config = test_config(hevy_base_url);
        config.allowed_hosts = hosts.iter().map(|host| (*host).to_owned()).collect();
        build(config)
    }

    fn build(config: Config) -> Router {
        let hevy = HevyClient::new(&config.hevy_base_url).unwrap();
        let limiter = Arc::new(Limiter::new(100_000, 100_000).unwrap());
        let tools = Arc::new(HevyMcpService::router(&config.tool_access).unwrap());
        build_router(config, hevy, limiter, tools)
    }

    /// Status of a bearer-carrying `initialize` sent with a given `Host`.
    async fn initialize_with_host(app: Router, host: &str) -> StatusCode {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::HOST, host)
                .header(header::AUTHORIZATION, "Bearer request-hevy-key")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    /// The published default must not carry any deployment's public origin.
    /// rmcp answers 403 to a Host outside `allowed_hosts`.
    #[tokio::test]
    async fn default_allowed_hosts_are_loopback_only() {
        for (host, rejected) in [
            ("localhost", false),
            ("127.0.0.1", false),
            ("hevy-mcp.example", true),
            ("evil.example", true),
        ] {
            let status = initialize_with_host(router("https://api.hevyapp.com"), host).await;
            assert_eq!(
                status == StatusCode::FORBIDDEN,
                rejected,
                "{host} returned {status}"
            );
        }
    }

    #[tokio::test]
    async fn a_configured_public_host_is_accepted() {
        let status = initialize_with_host(
            router_with_hosts("https://api.hevyapp.com", &["hevy-mcp.example"]),
            "hevy-mcp.example",
        )
        .await;
        assert_ne!(status, StatusCode::FORBIDDEN);
    }

    async fn initialize_with_origin(app: Router, origin: Option<&str>) -> StatusCode {
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header(header::HOST, "hevy-mcp.example")
            .header(header::AUTHORIZATION, "Bearer request-hevy-key")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        app.oneshot(
            request
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }

    /// MCP Streamable HTTP: a browser `Origin` outside the allow-list is
    /// refused with 403; no `Origin` (a non-browser client) and the public
    /// origin pass, as does an explicitly configured one.
    #[tokio::test]
    async fn origin_is_validated_but_not_required() {
        let app = || router_with_hosts("https://api.hevyapp.com", &["hevy-mcp.example"]);
        assert_eq!(initialize_with_origin(app(), None).await, StatusCode::OK);
        assert_eq!(
            initialize_with_origin(app(), Some("https://hevy-mcp.example")).await,
            StatusCode::OK
        );
        assert_eq!(
            initialize_with_origin(app(), Some("http://localhost:6274")).await,
            StatusCode::OK
        );
        assert_eq!(
            initialize_with_origin(app(), Some("https://evil.example")).await,
            StatusCode::FORBIDDEN
        );
        let mut config = test_config("https://api.hevyapp.com");
        config.allowed_hosts = vec!["hevy-mcp.example".to_owned()];
        config.allowed_origins = Some(vec!["https://client.example".to_owned()]);
        assert_eq!(
            initialize_with_origin(build(config.clone()), Some("https://client.example")).await,
            StatusCode::OK
        );
        assert_eq!(
            initialize_with_origin(build(config), Some("https://hevy-mcp.example")).await,
            StatusCode::FORBIDDEN
        );
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Capture {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    thread_local! {
        static CAPTURE: std::cell::RefCell<Option<Capture>> = const {
            std::cell::RefCell::new(None)
        };
    }

    /// Writes to this thread's capture, if one is installed.
    struct CaptureWriter(Option<Capture>);

    impl std::io::Write for CaptureWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0
                .as_mut()
                .map_or(Ok(bytes.len()), |sink| sink.write(bytes))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Capture {
        /// One global DEBUG subscriber for the whole test binary, with a
        /// per-thread sink. Thread-local subscribers disturb tracing's
        /// per-callsite interest cache when tests run in parallel; one global
        /// subscriber is also what production has. `#[tokio::test]` runs on
        /// one thread, so the sink sees every event the test causes.
        fn install(&self) {
            static SUBSCRIBER: std::sync::Once = std::sync::Once::new();
            SUBSCRIBER.call_once(|| {
                tracing::subscriber::set_global_default(
                    tracing_subscriber::fmt()
                        .json()
                        .with_max_level(tracing::Level::DEBUG)
                        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::NEW)
                        .with_writer(|| {
                            CaptureWriter(
                                CAPTURE
                                    .try_with(|slot| slot.borrow().clone())
                                    .ok()
                                    .flatten(),
                            )
                        })
                        .finish(),
                )
                .unwrap();
            });
            tracing::callsite::rebuild_interest_cache();
            CAPTURE.with(|slot| slot.replace(Some(self.clone())));
        }

        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    /// A 401 logs one WARN line with fixed fields. No header value, query
    /// string or body of a refused request (401 or 403) is logged, at DEBUG.
    #[tokio::test]
    async fn rejections_log_fixed_fields_and_no_request_secrets() {
        const SENTINELS: &[&str] = &[
            "sentinel-authz-value",
            "sentinel-cookie-value",
            "sentinel-agent-value",
            "sentinel-query-value",
            "sentinel-body-value",
        ];
        let capture = Capture::default();
        capture.install();

        let mut config = test_config("https://api.hevyapp.com");
        config.allowed_hosts = vec!["hevy-mcp.example".to_owned()];
        let app = build(config);
        let send = |authorization: Option<&'static str>, origin: Option<&'static str>| {
            let mut request = Request::builder()
                .method("POST")
                .uri("/mcp?api_key=sentinel-query-value")
                .header(header::HOST, "hevy-mcp.example")
                .header(header::COOKIE, "session=sentinel-cookie-value")
                .header(header::USER_AGENT, "sentinel-agent-value")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream");
            if let Some(authorization) = authorization {
                request = request.header(header::AUTHORIZATION, authorization);
            }
            if let Some(origin) = origin {
                request = request.header(header::ORIGIN, origin);
            }
            let request = request
                .body(Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"sentinel-body-value","version":"1"}}}"#,
                ))
                .unwrap();
            app.clone().oneshot(request)
        };
        let statuses = [
            send(None, None).await.unwrap().status(),
            send(Some("Basic sentinel-authz-value"), None)
                .await
                .unwrap()
                .status(),
            send(
                Some("Bearer sentinel-authz-value"),
                Some("https://evil.example"),
            )
            .await
            .unwrap()
            .status(),
        ];
        assert_eq!(
            statuses,
            [
                StatusCode::UNAUTHORIZED,
                StatusCode::UNAUTHORIZED,
                StatusCode::FORBIDDEN
            ]
        );
        let text = capture.text();
        for sentinel in SENTINELS {
            assert!(!text.contains(sentinel), "{sentinel} was logged: {text}");
        }
        assert!(
            text.contains("\"path\":\"/mcp\""),
            "no request span: {text}"
        );
        let reasons: Vec<(String, u64)> = text
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["fields"]["message"] == "request rejected")
            .map(|event| {
                let fields = &event["fields"];
                assert_eq!(fields["path_class"], "mcp", "{fields}");
                assert_eq!(fields["method"], "POST", "{fields}");
                (
                    fields["reason"].as_str().unwrap().to_owned(),
                    fields["status"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            reasons,
            [
                ("missing_bearer".to_owned(), 401),
                ("missing_bearer".to_owned(), 401)
            ],
            "{text}"
        );
    }

    /// Hevy's message can quote what the user submitted.
    #[tokio::test]
    async fn default_filter_keeps_tool_errors_out_of_the_log() {
        let hevy = MockServer::start().await;
        Mock::given(path("/v1/workouts/count"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"message": "sentinel-note bad"})),
            )
            .mount(&hevy)
            .await;
        let capture = Capture::default();
        capture.install();
        tool_call_envelope(
            router_with_hosts(&hevy.uri(), &["hevy-mcp.example"]),
            "count_workouts",
        )
        .await;

        let filter: tracing_subscriber::filter::Targets = DEFAULT_LOG_FILTER.parse().unwrap();
        let text = capture.text();
        let mut leaks = text
            .lines()
            .filter(|line| line.contains("sentinel-note"))
            .peekable();
        assert!(leaks.peek().is_some(), "rmcp no longer logs it: {text}");
        for line in leaks {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            let level: tracing::Level = event["level"].as_str().unwrap().parse().unwrap();
            assert!(
                !filter.would_enable(event["target"].as_str().unwrap(), &level),
                "{line}"
            );
        }
    }

    #[tokio::test]
    async fn a_malformed_id_reaches_neither_the_audit_log_nor_the_span() {
        let capture = Capture::default();
        capture.install();
        mcp_request(
            router_with_hosts("http://127.0.0.1:1", &["hevy-mcp.example"]),
            "k",
            "tools/call",
            serde_json::json!({"name": "get_workout", "arguments": {"workout_id": "free text"}}),
        )
        .await;
        let text = capture.text();
        let resources: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter_map(|event| match event["target"].as_str() {
                Some("hevy_mcp::audit") => Some(event["fields"]["resource"].clone()),
                _ if event["span"]["name"] == "mcp.tool" => Some(event["span"]["resource"].clone()),
                _ => None,
            })
            .collect();
        assert_eq!(resources, ["<invalid>", "<invalid>"], "{text}");
    }

    /// rmcp refuses these before the tool body runs, so the body cannot log them.
    #[tokio::test]
    async fn refused_tool_calls_are_audited_and_counted_without_their_input() {
        let capture = Capture::default();
        capture.install();
        let app = router_with_hosts("http://127.0.0.1:1", &["hevy-mcp.example"]);
        for (tool, arguments) in [
            (
                "get_routine_folder",
                serde_json::json!({"folder_id": "sentinel-argument"}),
            ),
            ("sentinel-tool", serde_json::json!({})),
        ] {
            mcp_request(
                app.clone(),
                "k",
                "tools/call",
                serde_json::json!({"name": tool, "arguments": arguments}),
            )
            .await;
        }
        let text = capture.text();
        let events: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["target"] == "hevy_mcp::audit")
            .collect();
        assert_eq!(events.len(), 2, "{text}");
        for (event, tool) in events.iter().zip(["get_routine_folder", "<unknown>"]) {
            let fields = &event["fields"];
            assert_eq!(fields["method"], tool);
            assert_eq!(fields["outcome"], "error");
            assert_eq!(fields["error_class"], "invalid_params");
            assert_eq!(fields["token_hash"], audit::token_hash("k"));
            assert!(!event.to_string().contains("sentinel"), "{event}");
            assert_eq!(
                metrics::TOOL_CALLS_TOTAL
                    .with_label_values(&[tool, "error"])
                    .get(),
                1
            );
        }
    }

    #[tokio::test]
    async fn health_is_public_without_a_hevy_key() {
        let response = router("https://api.hevyapp.com")
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["name"], "hevy-mcp");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["status"], "ok");
    }

    #[tokio::test]
    async fn mcp_without_bearer_returns_bare_401() {
        let response = router("https://api.hevyapp.com")
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
        assert!(!response.headers().contains_key("resource_metadata"));
    }

    #[tokio::test]
    async fn oversized_request_is_rejected() {
        let chunked = Body::from_stream(futures::stream::iter([Ok::<_, std::io::Error>(
            vec![b' '; MAX_REQUEST_BYTES + 1],
        )]));
        for (body, length, expected) in [
            (
                Body::empty(),
                Some(MAX_REQUEST_BYTES + 1),
                StatusCode::PAYLOAD_TOO_LARGE,
            ),
            // rmcp answers 500 when reading the body fails.
            (chunked, None, StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            let mut request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::HOST, "localhost")
                .header(header::AUTHORIZATION, "Bearer k")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream");
            if let Some(length) = length {
                request = request.header(header::CONTENT_LENGTH, length);
            }
            let response = router("https://api.hevyapp.com")
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
        }
    }

    #[tokio::test]
    async fn oauth_discovery_and_unknown_paths_are_plain_404() {
        for uri in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/mcp",
            "/.well-known/openid-configuration",
            "/oauth-protected-resource/mcp",
            "/openid-configuration",
            "/no-such-path",
        ] {
            let response = router("https://api.hevyapp.com")
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert!(
                response.headers().get(header::WWW_AUTHENTICATE).is_none(),
                "{uri}"
            );
            assert!(
                !response.headers().contains_key("resource_metadata"),
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn mcp_rejects_empty_and_non_bearer_authorization() {
        for authorization in ["Bearer ", "Basic abc"] {
            let response = router("https://api.hevyapp.com")
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/mcp")
                        .header(header::AUTHORIZATION, authorization)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
        }
    }

    #[tokio::test]
    async fn sigterm_lets_a_running_tool_call_finish() {
        let hevy = MockServer::start().await;
        Mock::given(path("/v1/workouts/count"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"workout_count": 7}))
                    .set_delay(Duration::from_secs(1)),
            )
            .mount(&hevy)
            .await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let metrics_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(serve(listener, router(&hevy.uri()), metrics_listener));
        let request = reqwest::Client::new()
            .post(url)
            .bearer_auth("k")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"count_workouts","arguments":{}}}"#,
            );
        let call = tokio::spawn(async move { request.send().await?.text().await });
        while hevy.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        std::process::Command::new("kill")
            .args(["-TERM", &std::process::id().to_string()])
            .status()
            .unwrap();
        let answer = call.await.unwrap().unwrap();
        assert!(answer.contains("workout_count"), "{answer}");
        server.await.unwrap().unwrap();
    }

    /// Drive a tool call and return the JSON-RPC envelope a client receives.
    async fn tool_call_envelope(app: Router, tool: &str) -> serde_json::Value {
        mcp_request(
            app,
            "k",
            "tools/call",
            serde_json::json!({"name": tool, "arguments": {}}),
        )
        .await
    }

    async fn mcp_request(
        app: Router,
        key: &str,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header(header::HOST, "hevy-mcp.example")
                    .header(header::AUTHORIZATION, format!("Bearer {key}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .body(Body::from(
                        serde_json::json!({
                            "jsonrpc": "2.0", "id": 1, "method": method, "params": params
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    #[tokio::test]
    async fn initialize_names_this_server() {
        let answer = mcp_request(
            router_with_hosts("https://api.hevyapp.com", &["hevy-mcp.example"]),
            "k",
            "initialize",
            serde_json::json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "t", "version": "1"}
            }),
        )
        .await;
        let info = &answer["result"]["serverInfo"];
        assert_eq!(info["name"], "hevy-mcp");
        assert_eq!(info["version"], env!("CARGO_PKG_VERSION"));
    }

    /// Protocol 2026-07-28 has no `initialize`: each request names its version.
    #[tokio::test]
    async fn protocol_2026_07_28_discovers_and_calls_tools() {
        let hevy = MockServer::start().await;
        Mock::given(path("/v1/workouts/count"))
            .and(wiremock_header("api-key", "k"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"workout_count": 7})),
            )
            .expect(1)
            .mount(&hevy)
            .await;
        let app = router(&hevy.uri());
        let send = async |method: &str, mut params: serde_json::Value| {
            params["_meta"] = serde_json::json!({
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"},
                "io.modelcontextprotocol/clientCapabilities": {},
            });
            let mut request = Request::builder()
                .method("POST")
                .uri("/mcp")
                .header(header::HOST, "localhost")
                .header(header::AUTHORIZATION, "Bearer k")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .header("mcp-protocol-version", "2026-07-28")
                .header("mcp-method", method);
            if let Some(name) = params["name"].as_str() {
                request = request.header("mcp-name", name);
            }
            let body = serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": method, "params": params
            });
            let request = request.body(Body::from(body.to_string())).unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{method}");
            let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        };
        let discovered = send("server/discover", serde_json::json!({})).await;
        let versions = discovered["result"]["supportedVersions"]
            .as_array()
            .unwrap();
        assert!(versions.contains(&"2026-07-28".into()), "{discovered}");
        let call = serde_json::json!({"name": "count_workouts", "arguments": {}});
        let answer = send("tools/call", call).await;
        assert_eq!(
            answer["result"]["structuredContent"]["workout_count"], 7,
            "{answer}"
        );
    }

    /// What a caller writes to tell "unreadable" from "empty".
    fn caller_sees_rate_limit(envelope: &serde_json::Value) -> bool {
        envelope
            .get("error")
            .and_then(|error| error.get("data"))
            .and_then(|data| data.get("class"))
            .and_then(serde_json::Value::as_str)
            == Some("rate_limited")
    }

    /// A rate limit and an empty read must not be the same silence.
    ///
    /// Both rate limits are matched by one predicate on `data.class`; an empty
    /// list and a zero count are successful results and match nothing.
    #[tokio::test]
    async fn a_rate_limit_never_arrives_as_an_empty_read() {
        // Our own per-bearer limiter, which answers before Hevy is called.
        let hevy_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/workouts/count"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"workout_count": 7})),
            )
            .mount(&hevy_server)
            .await;
        let mut config = test_config(&hevy_server.uri());
        config.allowed_hosts = vec!["hevy-mcp.example".to_owned()];
        let hevy = HevyClient::new(&config.hevy_base_url).unwrap();
        let tools = Arc::new(HevyMcpService::router(&config.tool_access).unwrap());
        let app = build_router(config, hevy, Arc::new(Limiter::new(1, 1).unwrap()), tools);

        let first = tool_call_envelope(app.clone(), "count_workouts").await;
        assert!(first.get("result").is_some(), "first call: {first}");
        assert!(!caller_sees_rate_limit(&first));

        let throttled = tool_call_envelope(app, "count_workouts").await;
        assert!(throttled.get("result").is_none(), "expected an error");
        assert!(
            caller_sees_rate_limit(&throttled),
            "local rate limit is invisible to a caller matching data.class: {throttled}"
        );
        // `message` is what a human reads: a sentence with the retry interval.
        let message = throttled["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("minute"),
            "the retry interval is gone from the human message: {message:?}"
        );
        assert_ne!(
            message,
            throttled["error"]["data"]["code"]
                .as_str()
                .unwrap_or_default(),
            "human message collapsed into the machine code"
        );

        // Hevy's own 429, forwarded.
        let throttling_hevy = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/workouts/count"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&throttling_hevy)
            .await;
        let upstream = tool_call_envelope(
            router_with_hosts(&throttling_hevy.uri(), &["hevy-mcp.example"]),
            "count_workouts",
        )
        .await;
        assert!(
            caller_sees_rate_limit(&upstream),
            "upstream rate limit is invisible to the same predicate: {upstream}"
        );

        // An empty page and a zero count are results, and match nothing.
        let empty_hevy = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/workouts"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"page": 1, "page_count": 1, "workouts": []})),
            )
            .mount(&empty_hevy)
            .await;
        let empty = tool_call_envelope(
            router_with_hosts(&empty_hevy.uri(), &["hevy-mcp.example"]),
            "list_workouts",
        )
        .await;
        assert!(empty.get("result").is_some(), "empty read must be a result");
        assert!(!caller_sees_rate_limit(&empty));
    }

    #[tokio::test]
    async fn upstream_errors_reach_the_client_with_status_and_safe_diagnostics() {
        for (status, body, expected) in [
            (
                400,
                serde_json::json!({"message": "field rejected: k\n"}),
                Some("field rejected: <redacted>"),
            ),
            (
                422,
                serde_json::json!({"error": "invalid exercise"}),
                Some("invalid exercise"),
            ),
            // How Hevy refuses a routine or custom exercise above the plan's limit.
            (
                403,
                serde_json::json!({"error": "routine-limit-exceeded", "message": "Routine limit exceeded"}),
                Some("Routine limit exceeded"),
            ),
            (500, serde_json::json!({"message": "x".repeat(5000)}), None),
            (
                502,
                serde_json::json!({"private_details": "do not forward"}),
                None,
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/workouts/count"))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
            let envelope = tool_call_envelope(
                router_with_hosts(&server.uri(), &["hevy-mcp.example"]),
                "count_workouts",
            )
            .await;
            let data = &envelope["error"]["data"];
            assert_eq!(data["status"], status);
            assert_eq!(data["class"], "upstream");
            assert_eq!(data["upstream_message"].as_str(), expected);
            let message = envelope["error"]["message"].as_str().unwrap();
            assert!(message.contains(&format!("HTTP {status}")), "{message}");
            assert!(message.contains(expected.unwrap_or("Hevy")), "{message}");
            assert!(envelope.get("result").is_none());
        }
        let unreachable = tool_call_envelope(
            router_with_hosts("http://127.0.0.1:1", &["hevy-mcp.example"]),
            "count_workouts",
        )
        .await;
        let data = &unreachable["error"]["data"];
        assert_eq!(data["class"], "upstream");
        assert_eq!(data["code"], "hevy_transport_error");
    }

    #[tokio::test]
    async fn a_write_with_an_unknown_outcome_says_to_check_first() {
        let create_folder = async |hevy_url: &str| {
            let envelope = mcp_request(
                router_with_hosts(hevy_url, &["hevy-mcp.example"]),
                "k",
                "tools/call",
                serde_json::json!({
                    "name": "create_routine_folder",
                    "arguments": {"body": {"routine_folder": {"title": "Legs"}}}
                }),
            )
            .await;
            envelope["error"]["message"].as_str().unwrap().to_owned()
        };
        for (status, body, unknown) in [
            (201, "{", true),
            (500, "", true),
            (504, "", true),
            (400, "", false),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/routine_folders"))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .expect(1)
                .mount(&server)
                .await;
            let message = create_folder(&server.uri()).await;
            assert_eq!(message.contains("may have saved"), unknown, "{message}");
            assert!(!message.contains("few minutes"), "{message}");
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (message, ()) = tokio::join!(create_folder(&url), async {
            let (stream, _) = listener.accept().await.unwrap();
            stream.readable().await.unwrap();
        });
        assert!(message.contains("may have saved"), "{message}");

        let message = create_folder("http://127.0.0.1:1").await;
        assert!(!message.contains("may have saved"), "{message}");
    }

    #[tokio::test]
    async fn a_failed_read_before_a_change_does_not_claim_a_change() {
        for (status, code, advice) in [
            (503, "hevy_upstream_error", "few minutes"),
            (200, "hevy_invalid_response", "invalid JSON"),
            (429, "hevy_rate_limited", "5 minutes"),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/body_measurements/2026-12-01"))
                .respond_with(ResponseTemplate::new(status).set_body_string("{"))
                .expect(1)
                .mount(&server)
                .await;
            let envelope = mcp_request(
                router_with_hosts(&server.uri(), &["hevy-mcp.example"]),
                "k",
                "tools/call",
                serde_json::json!({
                    "name": "update_body_measurement",
                    "arguments": {"date": "2026-12-01", "body": {"weight_kg": 80}}
                }),
            )
            .await;
            let message = envelope["error"]["message"].as_str().unwrap();
            assert_eq!(envelope["error"]["data"]["code"], code, "{message}");
            assert!(!message.contains("may have saved"), "{message}");
            assert!(message.contains(advice), "{message}");
        }
    }

    #[tokio::test]
    async fn a_taken_port_is_named_with_its_setting() {
        let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = taken.local_addr().unwrap();
        let error = listen(address, "SETTING").await.unwrap_err().to_string();
        assert_eq!(error, format!("cannot listen on {address} (SETTING)"));
    }

    #[tokio::test]
    async fn diagnostics_cannot_reconstruct_a_key_when_controls_are_removed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/workouts/count"))
            .respond_with(
                ResponseTemplate::new(422)
                    .set_body_json(serde_json::json!({"message": "bad fixture-\nkey field"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let envelope = mcp_request(
            router_with_hosts(&server.uri(), &["hevy-mcp.example"]),
            "fixture-key",
            "tools/call",
            serde_json::json!({"name": "count_workouts"}),
        )
        .await;
        assert_eq!(
            envelope["error"]["data"]["upstream_message"],
            "bad <redacted> field"
        );
    }

    #[tokio::test]
    async fn upstream_auth_missing_and_conflicting_resources_have_distinct_classes() {
        for (status, class, code) in [
            (401, "unauthorized", -32011),
            (403, "upstream", -32015),
            (404, "not_found", -32013),
            (409, "conflict", -32014),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/v1/workouts/count"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let envelope = tool_call_envelope(
                router_with_hosts(&server.uri(), &["hevy-mcp.example"]),
                "count_workouts",
            )
            .await;
            assert_eq!(envelope["error"]["code"], code);
            assert_eq!(envelope["error"]["data"]["class"], class);
        }
    }

    #[tokio::test]
    async fn request_bearer_is_forwarded_to_hevy_user_info() {
        let hevy_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/user/info"))
            .and(wiremock_header("api-key", "request-hevy-key"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "data": {"id": "hevy-user"}
            })))
            .expect(1)
            .mount(&hevy_server)
            .await;

        let answer = mcp_request(
            router_with_hosts(&hevy_server.uri(), &["hevy-mcp.example"]),
            "request-hevy-key",
            "tools/call",
            serde_json::json!({"name": "whoami"}),
        )
        .await;
        assert_eq!(
            answer["result"]["structuredContent"]["data"]["id"],
            "hevy-user"
        );
    }
}
