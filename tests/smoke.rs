use rust_http_server::config::Config;

#[test]
fn config_has_defaults() {
    let config = Config::from_env();
    assert!(!config.addr.is_empty());
}
