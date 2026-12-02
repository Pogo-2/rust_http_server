//! Logging setup.
//!
//! Logs are written with the `tracing` macros (`info!`, `warn!`, `error!`, ...).
//! They always go to stdout. If a PostHog project token is configured, they are
//! also exported to PostHog Logs over OpenTelemetry (OTLP/HTTP).

use std::collections::HashMap;

use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::config::Config;

/// Keeps the OpenTelemetry pipeline alive. Dropping it flushes any buffered logs
/// and shuts the exporter down, so hold it for the life of the program.
pub struct Telemetry {
    provider: Option<SdkLoggerProvider>,
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.take()
            && let Err(e) = provider.shutdown()
        {
            eprintln!("failed to shut down log exporter: {e}");
        }
    }
}

/// Install the global logger. Call once, at the start of `main`.
pub fn init(config: &Config) -> Telemetry {
    // Log level comes from RUST_LOG (e.g. "debug", "info,rust_http_server=debug").
    // Colours only when writing to a real terminal (not `docker logs` or a file).
    let stdout_layer = tracing_subscriber::fmt::layer()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")));

    let Some(token) = config.posthog_token.as_deref() else {
        tracing_subscriber::registry().with(stdout_layer).init();
        tracing::info!("POSTHOG_PROJECT_TOKEN not set; logging to stdout only");
        return Telemetry { provider: None };
    };

    let exporter = LogExporter::builder()
        .with_http()
        .with_protocol(Protocol::HttpBinary)
        // Used as-is, so it must include the full /i/v1/logs path.
        .with_endpoint(&config.posthog_logs_endpoint)
        .with_headers(HashMap::from([(
            "Authorization".to_string(),
            format!("Bearer {token}"),
        )]))
        .build()
        .expect("failed to build OTLP log exporter");

    let provider = SdkLoggerProvider::builder()
        .with_resource(
            Resource::builder()
                .with_service_name(config.service_name.clone())
                .build(),
        )
        // Batches logs on a background thread and sends them about once a second.
        .with_batch_exporter(exporter)
        .build();

    // The exporter's own HTTP client logs through `tracing` too. Filter those
    // crates out of the OTel layer so exporting a log doesn't create more logs.
    let otel_filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"))
        .add_directive("hyper=off".parse().unwrap())
        .add_directive("hyper_util=off".parse().unwrap())
        .add_directive("reqwest=off".parse().unwrap())
        .add_directive("rustls=off".parse().unwrap())
        .add_directive("opentelemetry=off".parse().unwrap());
    let otel_layer = OpenTelemetryTracingBridge::new(&provider).with_filter(otel_filter);

    tracing_subscriber::registry()
        .with(stdout_layer)
        .with(otel_layer)
        .init();

    tracing::info!(
        endpoint = %config.posthog_logs_endpoint,
        service = %config.service_name,
        "exporting logs to PostHog"
    );

    Telemetry {
        provider: Some(provider),
    }
}
