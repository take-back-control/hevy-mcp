//! OpenTelemetry trace export over OTLP/gRPC.
//!
//! Span attributes carry the same envelope as the audit log in `audit.rs`:
//! `tool`, `token_hash`, `resource`, `outcome` and `latency_ms`. Never add
//! workout content, API keys or other free text.

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::{Resource, trace::SdkTracerProvider};
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::Layer;

/// Try to build an OTLP tracing `Layer`.
///
/// Returns `None` when `OTEL_EXPORTER_OTLP_ENDPOINT` is unset. The caller
/// must shut the provider down before exit, or the last spans are lost.
///
/// Configuration failures (invalid endpoint, Tonic transport errors) are
/// printed to stderr and swallowed: tracing is instrumentation, not
/// load-bearing. The function returns `None` on any error so startup is
/// never blocked.
pub fn try_build_otel_layer<S>() -> Option<(impl Layer<S>, SdkTracerProvider)>
where
    S: tracing::Subscriber + for<'span> tracing_subscriber::registry::LookupSpan<'span>,
{
    let endpoint = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT").ok()?;

    let resource = Resource::builder()
        .with_service_name("hevy-mcp")
        .with_attribute(opentelemetry::KeyValue::new(
            "service.version",
            env!("CARGO_PKG_VERSION"),
        ))
        .build();

    let exporter = match opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint)
        .build()
    {
        Ok(e) => e,
        Err(err) => {
            // tracing isn't set up yet so use eprintln — this only fires
            // at startup before the subscriber is installed.
            eprintln!("hevy-mcp: OTLP exporter init failed: {err}; disabling OTel tracing");
            return None;
        }
    };

    let provider = SdkTracerProvider::builder()
        .with_resource(resource)
        .with_batch_exporter(exporter)
        .build();

    let tracer = provider.tracer("hevy-mcp");
    Some((OpenTelemetryLayer::new(tracer), provider))
}
