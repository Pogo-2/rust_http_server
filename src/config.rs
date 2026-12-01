use std::env;
use std::path::PathBuf;

/// Runtime configuration for the server.
#[derive(Debug, Clone)]
pub struct Config {
    /// Address to bind, e.g. `127.0.0.1:8080`.
    pub addr: String,
    /// Directory that static assets (and later `.wasm` files) are served from.
    pub static_dir: PathBuf,
}

impl Config {
    /// Build config from environment variables, falling back to defaults.
    ///
    /// - `HTTP_ADDR`  (default `127.0.0.1:8080`)
    /// - `STATIC_DIR` (default `static`)
    pub fn from_env() -> Self {
        Self {
            addr: env::var("HTTP_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".to_string()),
            static_dir: env::var("STATIC_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("static")),
        }
    }
}
