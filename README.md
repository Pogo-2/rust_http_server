# rust_http_server

A small HTTP server in Rust for static sites. It serves whatever folder its
`STATIC_DIR` setting points at, with the details websites need: correct MIME
types (including `application/wasm`), HTTP range requests for streaming audio
and video, sensible caching, and logs that can be sent to PostHog.

The server knows nothing about any particular site. Sites live in their own
repos and use this server to host them, for example
[`personal-site`](https://github.com/Pogo-2/personal-site), which runs [bengermany.com](https://bengermany.com).

## Layout

```
src/
  main.rs             # thin entry point
  lib.rs              # library root (testable logic lives here)
  config.rs           # env-based configuration
  server.rs           # static file serving
  telemetry.rs        # logging to stdout + PostHog (OpenTelemetry)
static/               # placeholder page, served when no site is configured
tests/                # integration tests
```

## Run

```sh
cargo run
# then visit http://127.0.0.1:8080
```

With no configuration it serves the placeholder page in `static/`.

## Serving a site

Point `STATIC_DIR` at the site's folder:

```powershell
$env:STATIC_DIR = "C:\path\to\my-site\static"
cargo run --release
```

Sites usually wrap this in a script; `personal-site` has `./scripts/serve.ps1`,
which runs this server from the sibling folder.

**With Docker**, a site builds on this server's image and replaces its
placeholder page with its own files:

```dockerfile
FROM rust_http_server:latest
USER root
RUN rm -rf /app/static
COPY static /app/static
USER app
```

Or, for quick tests, mount a folder over it:

```sh
docker run --rm --init -p 8080:8080 -v /path/to/my-site:/app/static rust_http_server
```

### What the server does with files

- **Paths:** `/` and any folder serve that folder's `index.html`. Query
  strings and `#fragments` are ignored. `..`, drive letters and backslashes
  are rejected, so requests can't escape the static folder.
- **MIME types:** HTML, JS, CSS, JSON, XML, PDF, web app manifests,
  WebAssembly, fonts (WOFF, WOFF2), images (SVG, PNG, JPEG, WebP, AVIF, GIF,
  icons), audio and video (WebM, M4A, MP3, Ogg, MP4), contact cards (`.vcf`)
  and calendar files (`.ics`) get their proper `Content-Type`. Anything else
  is sent as `application/octet-stream`.
- **Range requests:** `Range: bytes=...` gets a `206 Partial Content`, which
  browsers rely on to stream and seek audio and video. Files are streamed
  from disk in chunks, never loaded into memory whole.
- **Caching:** audio and video (`.webm`, `.m4a`, `.mp3`, `.ogg`) may be
  cached by browsers for a week. Everything else is sent with
  `Cache-Control: no-cache`, so changes show up on the next refresh.
- **Revalidation:** every file carries an `ETag` (from its size and
  modification time) and a `Last-Modified` date. A browser that sends back a
  matching `If-None-Match`, or an `If-Modified-Since` no older than the file,
  gets a `304 Not Modified` with no body. When both are sent, the ETag wins
  (RFC 9110).
- **Concurrency:** each connection gets its own thread.

## Docker

The image contains just the server and its placeholder page:

```sh
docker build -t rust_http_server:latest .
docker run --rm --init -p 8080:8080 rust_http_server
# or: docker compose up --build
```

- The image is built in two stages. A Rust image compiles the server, and
  only the binary and `static/` are copied into a slim Debian image, where it
  runs as a non-root user.
- Inside the container, `HTTP_ADDR` defaults to `0.0.0.0:8080` and
  `STATIC_DIR` to `/app/static` (set in the `Dockerfile`), because
  `127.0.0.1` would not be reachable from outside the container.
- To use a different host port, change the left side of the port mapping, for
  example `-p 3000:8080` or `"3000:8080"` in `compose.yaml`.
- Settings can be overridden with `-e`, for example
  `docker run -e HTTP_ADDR=0.0.0.0:9000 -p 9000:9000 rust_http_server`, or in
  the `environment:` section of `compose.yaml`.
- **Stopping:** on Ctrl+C or SIGTERM (`docker stop`, or a deploy replacing
  the container), the server stops accepting connections, gives open ones up
  to 8 seconds to finish (a download, streaming audio), then exits, flushing
  any buffered logs. Docker's own limit before it force-kills is 10 seconds.
  `--init` (or `init: true` in Compose) is still recommended, so signals reach
  the server as process 1's child.
- **Sharing the image:** sites build on `rust_http_server:latest`, either from
  your local Docker or from the published image below.

### Published image

On every push to `main`, the **Publish image** workflow
(`.github/workflows/publish.yml`) runs the tests and clippy, then pushes the
image to Amazon ECR as `rust_http_server:<commit sha>` and `:latest`. Pull
requests run the tests only.

It signs in to AWS with OpenID Connect (no stored keys), using these
repository variables: `AWS_REGION` and `AWS_SERVER_ROLE_ARN`. The ECR
repository and role are created by the Terraform in `personal-site/infra`;
see the Deployment section of its README.

Publishing doesn't redeploy sites built on the image: run the site's own
deploy workflow afterwards to pick up a new server.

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
| `TRUSTED_PROXY_HOPS` | `1` | How many proxies in front of the server append to `X-Forwarded-For`: `1` for a load balancer, `2` with a CDN (e.g. Cloudflare's proxy) in front of that. Decides which entry is logged as `client`. |
| `CANONICAL_HOST` | unset | The site's main host name, e.g. `example.com`. Requests for `www.example.com` get a `301` to the same path on `https://example.com`, so each page has one address (better for search engines and analytics). Other hosts, including the IP address health checks use, are served as usual. |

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

Each request produces one log, written once the response has been sent, with
structured fields you can filter on in PostHog:

| Field | Meaning |
|-------|---------|
| `method`, `path`, `status`, `bytes` | The request and the response size |
| `ms` | Time from accepting the connection to the last byte sent |
| `gzip` | Whether a precompressed `.gz` file was sent |
| `range` | The `Range` header, for media streaming |
| `client` | The visitor's address: the `X-Forwarded-For` entry `TRUSTED_PROXY_HOPS` from the end (added by your proxies, not the client), or the TCP peer if there's no proxy |
| `user_agent`, `referer` | Those request headers, cut to 256 bytes |
| `sent` | `false` if the client disconnected before getting the whole response |

Responses with status 500 and above are logged at `error` level, the rest at `info`.

Each proxy appends the address it got the request from, so with N proxies
the visitor's address is N entries from the end. Set `TRUSTED_PROXY_HOPS` to
the number of proxies: `1` (the default) for a load balancer alone, `2` once
a CDN such as Cloudflare's proxy sits in front of it.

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
