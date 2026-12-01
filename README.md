# rust_http_server

A small HTTP server in Rust. The long-term goal is to serve WebAssembly and other static assets.

## Layout

```
src/
  main.rs     # thin entry point
  lib.rs      # library root (testable logic lives here)
  config.rs   # env-based configuration
  server.rs   # TCP listener + request handling (placeholder)
static/       # files to be served (HTML, .wasm, etc.)
tests/        # integration tests
```

## Run

```sh
cargo run
# then visit http://127.0.0.1:8080
```

Configuration via environment variables:

| Variable     | Default          |
|--------------|------------------|
| `HTTP_ADDR`  | `127.0.0.1:8080` |
| `STATIC_DIR` | `static`         |

## Test

```sh
cargo test
```
