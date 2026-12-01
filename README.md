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

## Docker

With Docker Compose:

```sh
docker compose up --build
# then visit http://localhost:8080
```

Or with plain Docker:

```sh
docker build -t rust_http_server .
docker run --rm --init -p 8080:8080 rust_http_server
```

- The image is built in two stages. A Rust image compiles a release binary,
  and only that binary and `static/` are copied into a slim Debian image. The
  server runs there as a non-root user.
- Inside the container, `HTTP_ADDR` defaults to `0.0.0.0:8080` (set in the
  `Dockerfile`), because `127.0.0.1` would not be reachable from outside the
  container.
- To use a different host port, change the left side of the port mapping, for
  example `-p 3000:8080` or `"3000:8080"` in `compose.yaml`.
- Settings can be overridden with `-e`, for example
  `docker run -e HTTP_ADDR=0.0.0.0:9000 -p 9000:9000 rust_http_server`, or in
  the `environment:` section of `compose.yaml`.
- `--init` (or `init: true` in Compose) makes Ctrl+C and `docker stop` shut
  the server down immediately.

## Configuration

The server is configured entirely through **environment variables**. There is no
config file. Every setting has a default, so `cargo run` works with no setup.

| Variable     | Default          | What it controls                                                        |
|--------------|------------------|-------------------------------------------------------------------------|
| `HTTP_ADDR`  | `127.0.0.1:8080` | The IP address and port the server listens on (`host:port`).            |
| `STATIC_DIR` | `static`         | The folder that files are served from (relative to where you run it). |
| `POSTHOG_PROJECT_TOKEN` | *(unset)* | PostHog project token (`phc_...`). If set, logs are also sent to PostHog. |
| `POSTHOG_LOGS_ENDPOINT` | `https://us.i.posthog.com/i/v1/logs` | Where logs are sent. Use `https://eu.i.posthog.com/i/v1/logs` for EU Cloud. |
| `OTEL_SERVICE_NAME` | `rust_http_server` | The `service.name` attached to every log in PostHog. |
| `RUST_LOG`   | `info`           | Log level: `error`, `warn`, `info`, `debug` or `trace`.             |

> **Note:** `STATIC_DIR` is read but not used yet. Every request currently gets a
> plain-text "hello" response. It will take effect once static and `.wasm` file
> serving is added.

### How it works

At startup, `main.rs` calls `Config::from_env()` (in `src/config.rs`). That
function reads each environment variable once:

- If the variable is set, its value is used as-is.
- If it is not set, the default from the table above is used.

The resulting `Config` struct is passed to `server::run`, which binds to
`config.addr`. Changing a setting means restarting the server with a different
environment variable. Nothing is reloaded while it is running.

### Setting the variables

PowerShell (applies to the current terminal session):

```powershell
$env:HTTP_ADDR = "0.0.0.0:3000"
$env:STATIC_DIR = "public"
cargo run
```

Bash / Git Bash (applies to just this one command):

```sh
HTTP_ADDR=0.0.0.0:3000 STATIC_DIR=public cargo run
```

To go back to the defaults in PowerShell, remove the variables:

```powershell
Remove-Item Env:HTTP_ADDR, Env:STATIC_DIR
```

Tips:

- `127.0.0.1` only accepts connections from your own machine. Use `0.0.0.0` to
  accept connections from other devices on your network. Windows Firewall may
  ask for permission.
- If the port is already in use, startup fails with an "address in use" error.
  Pick another port.

## Logging and PostHog

The server logs with the [`tracing`](https://docs.rs/tracing) crate. Logs always
print to the terminal (stdout). When `POSTHOG_PROJECT_TOKEN` is set, the same
logs are also sent to [PostHog Logs](https://posthog.com/docs/logs) using
OpenTelemetry (OTLP over HTTP). The setup lives in `src/telemetry.rs`.

Each request produces a log with structured fields (`method`, `path`, `peer`,
`status`), which you can filter on in PostHog.

### Setup

1. In PostHog, open **Project settings** and copy the **project token**
   (it starts with `phc_`). Don't use a personal API key (`phx_`).
2. Copy `.env.example` to `.env` and paste the token in:
   ```
   POSTHOG_PROJECT_TOKEN=phc_your_token_here
   ```
   If your project is on EU Cloud, also change `POSTHOG_LOGS_ENDPOINT`.
3. Run the server:
   - Docker: `docker compose up --build` reads `.env` automatically.
   - Locally: set the variable first, for example in PowerShell
     `$env:POSTHOG_PROJECT_TOKEN = "phc_..."`, then `cargo run`.
4. Make a request (`curl.exe http://localhost:8080/`), then open **Logs** in
   PostHog. Logs are sent in batches about once a second.

`.env` is listed in `.gitignore` and `.dockerignore`, so the token is never
committed or copied into the image.

### Troubleshooting

- On startup the server prints either `exporting logs to PostHog` or
  `POSTHOG_PROJECT_TOKEN not set; logging to stdout only`. That tells you
  whether the token was picked up.
- If sending fails (bad token, wrong endpoint, no network), an `ERROR
  opentelemetry_sdk ... BatchLogProcessor.ExportError` line appears in the
  terminal after about 10 seconds of retries. For more detail, run with
  `RUST_LOG=info,opentelemetry=debug`.
- Logs are buffered for up to about a second. If the process is killed, the last
  batch can be lost.

### Adding a new setting

1. Add a field to the `Config` struct in `src/config.rs`.
2. Read it in `Config::from_env()` with `env::var("YOUR_VAR")`, plus a default.
3. Document it in the table above.

## Test

```sh
cargo test
```
