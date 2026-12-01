use rust_http_server::{config::Config, server};

fn main() -> std::io::Result<()> {
    let config = Config::from_env();
    server::run(&config)
}
