use std::env;
use std::path::PathBuf;

/// Runtime configuration for the server.
#[derive(Debug, Clone)]
pub struct Config {
    /// Address to bind, e.g. `127.0.0.1:8080`.
    pub addr: String,
    /// Directory that static assets (and later `.wasm` files) are served from.
    pub static_dir: PathBuf,
    /// PostHog project token (`phc_...`). When `None`, logs go to stdout only.
    pub posthog_token: Option<String>,
    /// Full OTLP/HTTP logs URL for PostHog, including the `/i/v1/logs` path.
    pub posthog_logs_endpoint: String,
    /// `service.name` attached to every exported log.
    pub service_name: String,
    /// How many proxies in front of the server append to `X-Forwarded-For`
    /// (1 = a load balancer; 2 = a CDN in front of that). Used to log the
    /// visitor's address rather than a proxy's.
    pub trusted_proxy_hops: usize,
    /// The site's main host name, e.g. `example.com`. When set, requests for
    /// `www.` plus this name are redirected (301) to it, so every page has one
    /// address. `None` turns the redirect off.
    pub canonical_host: Option<String>,
}

impl Config {
    /// Build config from environment variables, falling back to defaults.
    ///
    /// - `HTTP_ADDR`             (default `127.0.0.1:8080`)
    /// - `STATIC_DIR`            (default `static`)
    /// - `POSTHOG_PROJECT_TOKEN` (default: unset, PostHog export disabled)
    /// - `POSTHOG_LOGS_ENDPOINT` (default `https://us.i.posthog.com/i/v1/logs`)
    /// - `OTEL_SERVICE_NAME`     (default `rust_http_server`)
    /// - `TRUSTED_PROXY_HOPS`    (default `1`, at most `server::MAX_PROXY_HOPS`)
    /// - `CANONICAL_HOST`        (default: unset, no `www.` redirect)
    pub fn from_env() -> Self {
        Self {
            addr: env::var("HTTP_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string()),
            static_dir: env::var("STATIC_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("static")),
            posthog_token: env::var("POSTHOG_PROJECT_TOKEN")
                .ok()
                .filter(|t| !t.trim().is_empty()),
            posthog_logs_endpoint: env::var("POSTHOG_LOGS_ENDPOINT")
                .unwrap_or_else(|_| "https://us.i.posthog.com/i/v1/logs".to_string()),
            service_name: env::var("OTEL_SERVICE_NAME")
                .unwrap_or_else(|_| "rust_http_server".to_string()),
            trusted_proxy_hops: env::var("TRUSTED_PROXY_HOPS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(1usize)
                .clamp(1, crate::server::MAX_PROXY_HOPS),
            canonical_host: env::var("CANONICAL_HOST")
                .ok()
                .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|h| !h.is_empty()),
        }
    }
}
