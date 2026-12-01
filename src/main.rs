use rust_http_server::{config::Config, server, telemetry};

fn main() -> std::io::Result<()> {
    let config = Config::from_env();
    // Keep this guard alive until main returns so buffered logs get flushed.
    let _telemetry = telemetry::init(&config);
    server::run(&config)
}
