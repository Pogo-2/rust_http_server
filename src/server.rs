use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use tracing::{error, info, warn};

use crate::config::Config;

/// The most connections handled at once. Beyond this, new connections get a
/// quick 503 instead of another thread, so a flood of connections can't
/// exhaust threads or memory.
const MAX_CONNECTIONS: usize = 256;
/// The most bytes accepted for the request line and headers together.
const MAX_HEAD_BYTES: u64 = 16 * 1024;
/// How long a client may take to send its request (and to send each further
/// chunk), so idle or deliberately slow connections don't hold a thread forever.
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a single write may block on a client that has stopped reading.
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// On SIGTERM (a deploy replacing the container) or Ctrl+C: how long to let
/// open connections finish before exiting. Docker waits 10 s before SIGKILL.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(8);

/// Start the server and handle connections until it's asked to stop.
///
/// Serves files from `config.static_dir`. Each connection is handled on its
/// own thread, so a slow client doesn't block everyone else; at most
/// `MAX_CONNECTIONS` are handled at once.
///
/// On SIGTERM or Ctrl+C it stops accepting, gives open connections up to
/// `SHUTDOWN_GRACE` to finish (a PDF download, streaming audio), then returns,
/// so `main` can flush buffered logs.
pub fn run(config: &Config) -> std::io::Result<()> {
    let _ = TRUSTED_PROXY_HOPS.set(config.trusted_proxy_hops);
    let _ = CANONICAL_HOST.set(config.canonical_host.clone());
    let listener = TcpListener::bind(&config.addr)?;
    info!(addr = %config.addr, "listening on http://{}", config.addr);

    // The signal handler sets this flag, then connects to the listener once
    // so the blocking accept() wakes up and sees it.
    let stopping = Arc::new(AtomicBool::new(false));
    {
        let stopping = Arc::clone(&stopping);
        let wake = wake_address(listener.local_addr()?);
        if let Err(e) = ctrlc::set_handler(move || {
            stopping.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(&wake, Duration::from_secs(1));
        }) {
            warn!(error = %e, "can't handle shutdown signals; stopping will be abrupt");
        }
    }

    let static_dir = Arc::new(config.static_dir.clone());
    if !static_dir.is_dir() {
        warn!(dir = %static_dir.display(), "static directory does not exist");
    }

    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        if stopping.load(Ordering::SeqCst) {
            break;
        }
        match stream {
            Ok(mut stream) => {
                // Timeouts apply to every read and write on this connection.
                let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
                let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));

                if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    active.fetch_sub(1, Ordering::SeqCst);
                    warn!("too many connections; answering 503");
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nRetry-After: 1\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                let static_dir = Arc::clone(&static_dir);
                let active = Arc::clone(&active);
                thread::spawn(move || {
                    if let Err(e) = handle_connection(stream, &static_dir) {
                        warn!(error = %e, "connection error");
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(e) => error!(error = %e, "accept error"),
        }
    }

    let open = active.load(Ordering::SeqCst);
    info!(
        open,
        "shutting down: no new connections; letting open ones finish"
    );
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    while active.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    let left = active.load(Ordering::SeqCst);
    if left > 0 {
        warn!(left, "stopped with connections still open");
    } else {
        info!("stopped cleanly");
    }
    Ok(())
}

/// Where to connect to wake our own accept(): the listener's address, with
/// a wildcard (0.0.0.0, ::) replaced by loopback, which a client can connect to.
fn wake_address(addr: std::net::SocketAddr) -> std::net::SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let ip = match addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(v6) if v6.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    std::net::SocketAddr::new(ip, addr.port())
}

/// The parts of a request this server uses.
#[derive(Debug, PartialEq)]
struct RequestHead {
    method: String,
    target: String,
    /// The `Range` header, used for streaming media.
    range: Option<String>,
    /// The `If-None-Match` header: ETags the browser already has cached.
    if_none_match: Option<String>,
    /// The `If-Modified-Since` header: the version date the client has cached.
    if_modified_since: Option<String>,
    /// Whether `Accept-Encoding` allows gzip.
    accepts_gzip: bool,
    /// For the request log only (truncated to `MAX_LOGGED_HEADER` bytes).
    user_agent: Option<String>,
    referer: Option<String>,
    /// The `Host` header (truncated like the logged headers).
    host: Option<String>,
    /// The last few `X-Forwarded-For` entries (oldest first): the ones the
    /// proxies in front of the server added. Earlier entries come from the client.
    forwarded_tail: Vec<String>,
}

/// Longest header value copied into the request log.
const MAX_LOGGED_HEADER: usize = 256;

/// `value`, trimmed and cut to at most `MAX_LOGGED_HEADER` bytes.
fn for_log(value: &str) -> String {
    let value = value.trim();
    let mut end = value.len().min(MAX_LOGGED_HEADER);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

/// The most proxies `TRUSTED_PROXY_HOPS` can name (and so the most
/// `X-Forwarded-For` entries kept).
pub const MAX_PROXY_HOPS: usize = 4;

/// How many proxies in front of the server append to `X-Forwarded-For`:
/// 1 for the Lightsail load balancer alone, 2 with Cloudflare's proxy in front
/// of it too. Set once at startup from the config.
static TRUSTED_PROXY_HOPS: OnceLock<usize> = OnceLock::new();

/// The site's main host name (`CANONICAL_HOST`), if set. Set once at startup.
static CANONICAL_HOST: OnceLock<Option<String>> = OnceLock::new();

/// Where to send a request for the `www.` version of the canonical host: the
/// same path on `https://<canonical>`. `None` for every other host (including
/// health checks, which use an IP address), and for targets that aren't paths.
fn www_redirect(host: Option<&str>, canonical: Option<&str>, target: &str) -> Option<String> {
    let canonical = canonical?;
    let host = host?.trim().trim_end_matches('.');
    // Drop a port ("www.example.com:443"); host names never contain ':'.
    let name = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    let bare = name.strip_prefix("www.")?;
    if !bare.eq_ignore_ascii_case(canonical) || !target.starts_with('/') {
        return None;
    }
    Some(format!("https://{canonical}{target}"))
}

/// The last `MAX_PROXY_HOPS` entries of an `X-Forwarded-For` value, oldest
/// first. Taken before any truncation, so a long made-up header can't push
/// the proxies' entries out.
fn forwarded_tail(value: &str) -> Vec<String> {
    let mut tail: Vec<String> = value
        .rsplit(',')
        .map(str::trim)
        .take(MAX_PROXY_HOPS)
        .take_while(|e| !e.is_empty())
        .map(for_log)
        .collect();
    tail.reverse();
    tail
}

/// The visitor's address for the log. Each trusted proxy appends the address
/// it got the request from, so with `hops` proxies the visitor is `hops`
/// entries from the end. With fewer entries (a request that skipped a proxy),
/// the oldest one any proxy added. With none, the TCP peer.
fn client_addr(tail: &[String], hops: usize, peer: Option<std::net::SocketAddr>) -> String {
    tail.get(tail.len().saturating_sub(hops.max(1)))
        .cloned()
        .or_else(|| peer.map(|p| p.ip().to_string()))
        .unwrap_or_else(|| "-".to_string())
}

#[derive(Debug, PartialEq)]
enum HeadError {
    /// The client connected and closed without sending anything.
    Empty,
    /// The request line and headers were longer than `MAX_HEAD_BYTES`.
    TooLarge,
}

/// Read the request line and headers, reading at most `MAX_HEAD_BYTES`.
fn read_head(reader: impl BufRead) -> io::Result<Result<RequestHead, HeadError>> {
    let mut reader = reader.take(MAX_HEAD_BYTES);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(Err(HeadError::Empty));
    }
    let mut range = None;
    let mut if_none_match = None;
    let mut if_modified_since = None;
    let mut accepts_gzip = false;
    let mut user_agent = None;
    let mut referer = None;
    let mut host = None;
    let mut forwarded_tail_entries = Vec::new();
    let mut ended = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            ended = true;
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim();
            if name.eq_ignore_ascii_case("range") {
                range = Some(value.trim().to_string());
            } else if name.eq_ignore_ascii_case("if-none-match") {
                if_none_match = Some(value.trim().to_string());
            } else if name.eq_ignore_ascii_case("if-modified-since") {
                if_modified_since = Some(value.trim().to_string());
            } else if name.eq_ignore_ascii_case("accept-encoding") {
                accepts_gzip = accepts_encoding(value, "gzip");
            } else if name.eq_ignore_ascii_case("user-agent") {
                user_agent = Some(for_log(value));
            } else if name.eq_ignore_ascii_case("referer") {
                referer = Some(for_log(value));
            } else if name.eq_ignore_ascii_case("host") {
                host = Some(for_log(value));
            } else if name.eq_ignore_ascii_case("x-forwarded-for") {
                forwarded_tail_entries = forwarded_tail(value);
            }
        }
    }
    // Ran out of budget before the blank line that ends the headers.
    if !ended && reader.limit() == 0 {
        return Ok(Err(HeadError::TooLarge));
    }

    let mut parts = request_line.split_whitespace();
    Ok(Ok(RequestHead {
        method: parts.next().unwrap_or("-").to_string(),
        target: parts.next().unwrap_or("-").to_string(),
        range,
        if_none_match,
        if_modified_since,
        accepts_gzip,
        user_agent,
        referer,
        host,
        forwarded_tail: forwarded_tail_entries,
    }))
}

/// What gets sent after the headers.
enum Body {
    /// A small in-memory body (error messages).
    Bytes(Vec<u8>),
    /// `len` bytes of a file starting at `start`, streamed from disk in chunks
    /// so large files (audio) never have to be held in memory.
    File { file: File, start: u64, len: u64 },
}

impl Body {
    fn len(&self) -> u64 {
        match self {
            Body::Bytes(b) => b.len() as u64,
            Body::File { len, .. } => *len,
        }
    }
}

struct Response {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Body,
    /// Extra header lines, each without the trailing CRLF.
    headers: Vec<String>,
}

impl Response {
    fn text(status: u16, reason: &'static str, body: &str) -> Self {
        Self {
            status,
            reason,
            content_type: "text/plain; charset=utf-8",
            body: Body::Bytes(body.as_bytes().to_vec()),
            headers: Vec::new(),
        }
    }
}

/// Headers sent with every response, so browsers apply safe defaults.
/// (securityheaders.com and similar scanners check for these.)
const SECURITY_HEADERS: &[&str] = &[
    // Trust the declared Content-Type; never guess.
    "X-Content-Type-Options: nosniff",
    // Send only the origin (not the full path) to other sites.
    "Referrer-Policy: strict-origin-when-cross-origin",
    // Don't let other sites embed these pages in a frame (clickjacking).
    "X-Frame-Options: DENY",
    // Turn off powerful features a static site doesn't need.
    "Permissions-Policy: camera=(), microphone=(), geolocation=(), payment=(), usb=()",
    // Keep other sites' windows from reaching into ours.
    "Cross-Origin-Opener-Policy: same-origin",
    // Browsers only honour this over HTTPS: once seen, use HTTPS for a year.
    "Strict-Transport-Security: max-age=31536000",
];

fn handle_connection(mut stream: TcpStream, static_dir: &Path) -> io::Result<()> {
    let started = Instant::now();
    let peer = stream.peer_addr().ok();
    let (head, mut response) = match read_head(BufReader::new(&stream)) {
        Ok(Ok(head)) => {
            let canonical = CANONICAL_HOST.get().and_then(|c| c.as_deref());
            let redirect = www_redirect(head.host.as_deref(), canonical, &head.target);
            let response = match head.method.as_str() {
                "GET" | "HEAD" if redirect.is_some() => {
                    let mut r = Response::text(301, "Moved Permanently", "moved permanently\n");
                    r.headers
                        .push(format!("Location: {}", redirect.unwrap_or_default()));
                    r.headers
                        .push("Cache-Control: public, max-age=86400".to_string());
                    r
                }
                "GET" | "HEAD" => serve_static(
                    static_dir,
                    &head.target,
                    head.range.as_deref(),
                    head.if_none_match.as_deref(),
                    head.accepts_gzip,
                    head.if_modified_since.as_deref(),
                ),
                _ => Response::text(405, "Method Not Allowed", "method not allowed\n"),
            };
            (head, response)
        }
        Ok(Err(HeadError::Empty)) => return Ok(()),
        Ok(Err(HeadError::TooLarge)) => (
            RequestHead {
                method: "-".to_string(),
                target: "-".to_string(),
                range: None,
                if_none_match: None,
                if_modified_since: None,
                accepts_gzip: false,
                user_agent: None,
                referer: None,
                host: None,
                forwarded_tail: Vec::new(),
            },
            Response::text(
                431,
                "Request Header Fields Too Large",
                "request header fields too large\n",
            ),
        ),
        // Timed out while sending the request: nothing worth answering.
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            return Ok(());
        }
        Err(e) => return Err(e),
    };

    let send_head_only = head.method == "HEAD";
    let result = send(&mut stream, &mut response, send_head_only);

    // One line per request, after the response is sent, so `ms` covers the
    // whole exchange and `sent` says whether the client got all of it.
    let gzip = response
        .headers
        .iter()
        .any(|h| h == "Content-Encoding: gzip");
    let hops = TRUSTED_PROXY_HOPS.get().copied().unwrap_or(1);
    let client = client_addr(&head.forwarded_tail, hops, peer);
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    macro_rules! log_request {
        ($level:ident) => {
            $level!(
                method = %head.method,
                path = %head.target,
                status = response.status,
                bytes = response.body.len(),
                ms = (ms * 10.0).round() / 10.0,
                gzip,
                range = head.range.as_deref().unwrap_or(""),
                client = %client,
                user_agent = head.user_agent.as_deref().unwrap_or(""),
                referer = head.referer.as_deref().unwrap_or(""),
                sent = result.is_ok(),
                "request"
            )
        };
    }
    if response.status >= 500 {
        log_request!(error);
    } else {
        log_request!(info);
    }
    result
}

/// Write the status line, headers and (unless `head_only`) the body.
fn send(stream: &mut TcpStream, response: &mut Response, head_only: bool) -> io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        response.status,
        response.reason,
        response.content_type,
        response.body.len()
    );
    for h in SECURITY_HEADERS {
        head.push_str(h);
        head.push_str("\r\n");
    }
    if response.status == 405 {
        head.push_str("Allow: GET, HEAD\r\n");
    }
    for h in &response.headers {
        head.push_str(h);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");

    stream.write_all(head.as_bytes())?;
    if !head_only {
        match &mut response.body {
            Body::Bytes(b) => stream.write_all(b)?,
            Body::File { file, start, len } => {
                file.seek(SeekFrom::Start(*start))?;
                io::copy(&mut file.take(*len), stream)?;
            }
        }
    }
    stream.flush()
}

/// Parse a single-range `Range: bytes=...` header against a file of `size`
/// bytes. Returns the inclusive byte range, `Some(Err(()))` if the range can't
/// be satisfied, or `None` to ignore the header and send the whole file
/// (malformed, or several ranges, which browsers don't need for media).
fn parse_range(header: &str, size: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = header.strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (a, b) = (a.trim(), b.trim());
    let range = if a.is_empty() {
        // "bytes=-500": the last 500 bytes.
        let n: u64 = b.parse().ok()?;
        if n == 0 || size == 0 {
            return Some(Err(()));
        }
        (size.saturating_sub(n), size - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() {
            size.saturating_sub(1)
        } else {
            b.parse::<u64>().ok()?.min(size.saturating_sub(1))
        };
        if start >= size || end < start {
            return Some(Err(()));
        }
        (start, end)
    };
    Some(Ok(range))
}

/// How long browsers may cache a file without checking back.
fn cache_control(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        // Big media that doesn't change between deploys: cache for a week.
        Some("webm") | Some("m4a") | Some("mp3") | Some("ogg") => {
            "Cache-Control: public, max-age=604800"
        }
        // Everything else: always check for a newer version.
        _ => "Cache-Control: no-cache",
    }
}

/// Map a request path like `/js/main.js?v=2` to a file under `static_dir`.
fn serve_static(
    static_dir: &Path,
    target: &str,
    range: Option<&str>,
    if_none_match: Option<&str>,
    accepts_gzip: bool,
    if_modified_since: Option<&str>,
) -> Response {
    let not_found = || not_found_page(static_dir);

    let path = target.split(['?', '#']).next().unwrap_or("/");
    let Some(decoded) = percent_decode(path) else {
        return Response::text(400, "Bad Request", "bad request\n");
    };

    // Build the relative path from normal segments only. Anything like `..`,
    // a drive prefix or a backslash is rejected so requests can't escape
    // the static directory.
    let mut rel = PathBuf::new();
    for segment in decoded.split('/').filter(|s| !s.is_empty()) {
        if segment.contains('\\') || segment.contains(':') {
            return not_found();
        }
        let mut comps = Path::new(segment).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(c)), None) => rel.push(c),
            _ => return not_found(),
        }
    }

    let mut file = static_dir.join(&rel);
    if file.is_dir() {
        file.push("index.html");
    }

    if !file.is_file() {
        return not_found();
    }
    // A precompressed copy (`app.js.gz` beside `app.js`, made at build time)
    // is sent to browsers that accept gzip. Range requests always get the
    // original bytes, since ranges refer to them.
    let gz = gzip_sibling(&file);
    let send_gz = accepts_gzip && range.is_none() && gz.is_some();
    let body_path = if send_gz {
        gz.as_deref().unwrap_or(&file)
    } else {
        &file
    };

    let Ok(handle) = File::open(body_path) else {
        return not_found();
    };
    let (size, modified) = match handle.metadata() {
        Ok(m) if m.is_file() => (m.len(), m.modified().ok()),
        _ => return not_found(),
    };

    let mut etag = etag_for(size, modified);
    if send_gz {
        // A different representation needs a different ETag.
        etag.insert_str(etag.len() - 1, "-gz");
    }
    let mut headers = vec![
        "Accept-Ranges: bytes".to_string(),
        cache_control(&file).to_string(),
        format!("ETag: {etag}"),
    ];
    if let Some(modified) = modified {
        headers.push(format!("Last-Modified: {}", http_date(modified)));
    }
    if gz.is_some() {
        // Caches must keep the gzip and plain versions apart.
        headers.push("Vary: Accept-Encoding".to_string());
    }
    if send_gz {
        headers.push("Content-Encoding: gzip".to_string());
    }

    // The browser already has this exact version: answer "not modified" with
    // no body, instead of sending the file again. If-None-Match (ETags) wins
    // when both are sent (RFC 9110 §13.1.3); otherwise a client that only
    // knows the date (feed readers, crawlers, some caches) can use that.
    let fresh = match (if_none_match, if_modified_since) {
        (Some(h), _) => etag_matches(h, &etag),
        (None, Some(since)) => match (parse_http_date(since), modified) {
            (Some(since), Some(modified)) => unix_secs(modified) <= since,
            _ => false,
        },
        (None, None) => false,
    };
    if fresh {
        return Response {
            status: 304,
            reason: "Not Modified",
            content_type: content_type(&file),
            body: Body::Bytes(Vec::new()),
            headers,
        };
    }
    match range.and_then(|r| parse_range(r, size)) {
        Some(Ok((start, end))) => {
            headers.push(format!("Content-Range: bytes {start}-{end}/{size}"));
            Response {
                status: 206,
                reason: "Partial Content",
                content_type: content_type(&file),
                body: Body::File {
                    file: handle,
                    start,
                    len: end - start + 1,
                },
                headers,
            }
        }
        Some(Err(())) => {
            let mut r = Response::text(416, "Range Not Satisfiable", "range not satisfiable\n");
            r.headers.push(format!("Content-Range: bytes */{size}"));
            r
        }
        None => Response {
            status: 200,
            reason: "OK",
            content_type: content_type(&file),
            body: Body::File {
                file: handle,
                start: 0,
                len: size,
            },
            headers,
        },
    }
}

/// The site's own `404.html` (at the top of the static folder) if it has
/// one, so a mistyped link shows a real page; otherwise a short text message.
fn not_found_page(static_dir: &Path) -> Response {
    match std::fs::read(static_dir.join("404.html")) {
        Ok(html) => Response {
            status: 404,
            reason: "Not Found",
            content_type: "text/html; charset=utf-8",
            body: Body::Bytes(html),
            headers: vec!["Cache-Control: no-cache".to_string()],
        },
        Err(_) => Response::text(404, "Not Found", "not found\n"),
    }
}

/// `path` with `.gz` appended, if that file exists.
fn gzip_sibling(path: &Path) -> Option<PathBuf> {
    let mut name = path.file_name()?.to_os_string();
    name.push(".gz");
    let gz = path.with_file_name(name);
    // Only a copy at least as new as the original: a stale `.gz` left over
    // after the file was edited would otherwise serve the old content.
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    match (modified(&gz), modified(path)) {
        (Some(gz_time), Some(orig_time)) if gz.is_file() && gz_time >= orig_time => Some(gz),
        _ => None,
    }
}

/// Whether an `Accept-Encoding` header value allows `coding` (or `*`),
/// i.e. lists it without `q=0`.
fn accepts_encoding(header: &str, coding: &str) -> bool {
    header.split(',').any(|item| {
        let mut parts = item.split(';').map(str::trim);
        let name = parts.next().unwrap_or("");
        let refused = parts.any(|p| {
            p.strip_prefix("q=")
                .and_then(|q| q.trim().parse::<f32>().ok())
                .is_some_and(|q| q == 0.0)
        });
        (name.eq_ignore_ascii_case(coding) || name == "*") && !refused
    })
}

/// Whole seconds since the Unix epoch (0 for times before it).
fn unix_secs(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"]; // 1970-01-01 was a Thursday
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// (year, month 1-12, day 1-31) for a count of days since 1970-01-01
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// Days since 1970-01-01 for a civil date (the inverse of `civil_from_days`).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// An HTTP date (IMF-fixdate, RFC 9110 §5.6.7): "Sun, 06 Nov 1994 08:49:37 GMT".
fn http_date(t: std::time::SystemTime) -> String {
    let secs = unix_secs(t);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{}, {d:02} {} {y} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[days.rem_euclid(7) as usize],
        MONTHS[m as usize - 1],
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// Seconds since the epoch for an IMF-fixdate. Other (obsolete) date formats,
/// or anything malformed, give `None`, and the header is then ignored.
fn parse_http_date(s: &str) -> Option<i64> {
    let mut parts = s.split_whitespace();
    let _weekday = parts.next()?.strip_suffix(',')?;
    let day: u32 = parts.next()?.parse().ok()?;
    let month_name = parts.next()?;
    let month = MONTHS.iter().position(|m| *m == month_name)? as u32 + 1;
    let year: i64 = parts.next()?.parse().ok()?;
    let mut hms = parts.next()?.split(':').map(|n| n.parse::<i64>().ok());
    let (h, min, sec) = (hms.next()??, hms.next()??, hms.next()??);
    if parts.next()? != "GMT"
        || parts.next().is_some()
        || !(1..=31).contains(&day)
        || h > 23
        || min > 59
        || sec > 60
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + h * 3600 + min * 60 + sec)
}

/// A strong ETag from the file's size and modification time. Any deploy that
/// changes a file (or just rewrites it) changes its ETag.
fn etag_for(size: u64, modified: Option<std::time::SystemTime>) -> String {
    let nanos = modified
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    format!("\"{size:x}-{nanos:x}\"")
}

/// Whether an `If-None-Match` header matches `etag`: `*`, or any listed tag,
/// compared weakly (a `W/` prefix is ignored), as RFC 9110 requires.
fn etag_matches(header: &str, etag: &str) -> bool {
    header
        .split(',')
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("xml") => "application/xml",
        Some("pdf") => "application/pdf",
        Some("webmanifest") => "application/manifest+json",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        // Contact cards and calendar invites: phones open these in Contacts
        // or Calendar instead of downloading a mystery file.
        Some("vcf") => "text/vcard; charset=utf-8",
        Some("ics") => "text/calendar; charset=utf-8",
        // Browsers require this exact type for WebAssembly.instantiateStreaming.
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("webm") => "audio/webm",
        Some("mp4") => "video/mp4",
        Some("m4a") => "audio/mp4",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("glsl") | Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Decode `%XX` escapes. Returns `None` for malformed escapes or invalid UTF-8.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_request_head() {
        let req = "GET /a.mp3 HTTP/1.1\r\nHost: x\r\nRange: bytes=0-9\r\n\r\n";
        let head = read_head(io::Cursor::new(req)).unwrap().unwrap();
        assert_eq!(
            head,
            RequestHead {
                method: "GET".into(),
                target: "/a.mp3".into(),
                range: Some("bytes=0-9".into()),
                if_none_match: None,
                if_modified_since: None,
                accepts_gzip: false,
                user_agent: None,
                referer: None,
                host: Some("x".into()),
                forwarded_tail: Vec::new(),
            }
        );
        assert_eq!(
            read_head(io::Cursor::new("")).unwrap(),
            Err(HeadError::Empty)
        );
    }

    #[test]
    fn rejects_oversized_heads() {
        let huge = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(20_000));
        assert_eq!(
            read_head(io::Cursor::new(huge)).unwrap(),
            Err(HeadError::TooLarge)
        );
        let many = format!("GET / HTTP/1.1\r\n{}\r\n", "X: y\r\n".repeat(5_000));
        assert_eq!(
            read_head(io::Cursor::new(many)).unwrap(),
            Err(HeadError::TooLarge)
        );
        // Just under the limit is fine.
        let ok = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(16_000));
        assert!(read_head(io::Cursor::new(ok)).unwrap().is_ok());
    }

    #[test]
    fn decodes_percent_escapes() {
        assert_eq!(percent_decode("/a%20b").as_deref(), Some("/a b"));
        assert_eq!(percent_decode("/bad%2"), None);
    }

    #[test]
    fn rejects_traversal() {
        let dir = Path::new("static");
        for t in [
            "/../Cargo.toml",
            "/%2e%2e/Cargo.toml",
            "/..%2fCargo.toml",
            "/C:/Windows",
        ] {
            assert_eq!(
                serve_static(dir, t, None, None, false, None).status,
                404,
                "{t}"
            );
        }
    }

    #[test]
    fn every_response_has_security_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, Path::new("no-such-dir")).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(b"GET /missing HTTP/1.1\r\n\r\n").unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        server.join().unwrap();

        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        for header in SECURITY_HEADERS {
            assert!(
                response.contains(&format!("{header}\r\n")),
                "missing {header}"
            );
        }
    }

    #[test]
    fn wasm_mime_type() {
        assert_eq!(content_type(Path::new("x.wasm")), "application/wasm");
    }

    #[test]
    fn document_mime_types() {
        assert_eq!(content_type(Path::new("sitemap.xml")), "application/xml");
        assert_eq!(
            content_type(Path::new("resume/Resume.PDF")),
            "application/pdf"
        );
        assert_eq!(
            content_type(Path::new("site.webmanifest")),
            "application/manifest+json"
        );
        assert_eq!(content_type(Path::new("font.woff2")), "font/woff2");
        assert_eq!(
            content_type(Path::new("me.vcf")),
            "text/vcard; charset=utf-8"
        );
        assert_eq!(
            content_type(Path::new("talk.ICS")),
            "text/calendar; charset=utf-8"
        );
        assert_eq!(content_type(Path::new("shot.avif")), "image/avif");
        assert_eq!(content_type(Path::new("demo.mp4")), "video/mp4");
    }

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some(Ok((0, 99))));
        assert_eq!(parse_range("bytes=500-", 1000), Some(Ok((500, 999))));
        assert_eq!(parse_range("bytes=-100", 1000), Some(Ok((900, 999))));
        assert_eq!(parse_range("bytes=900-5000", 1000), Some(Ok((900, 999)))); // end clamped
        assert_eq!(parse_range("bytes=1000-", 1000), Some(Err(()))); // past the end
        assert_eq!(parse_range("bytes=0-1,5-9", 1000), None); // multiple: send whole file
        assert_eq!(parse_range("items=0-1", 1000), None);
    }

    #[test]
    fn formats_and_parses_http_dates() {
        use std::time::{Duration, UNIX_EPOCH};
        // The example in RFC 9110 §5.6.7.
        let t = UNIX_EPOCH + Duration::from_secs(784_111_777);
        assert_eq!(http_date(t), "Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(http_date(UNIX_EPOCH), "Thu, 01 Jan 1970 00:00:00 GMT");
        // Round trips across leap days and century rules.
        for secs in [0, 951_782_400, 1_709_164_799, 4_107_542_400, 1_765_197_296] {
            let t = UNIX_EPOCH + Duration::from_secs(secs);
            assert_eq!(
                parse_http_date(&http_date(t)),
                Some(secs as i64),
                "{}",
                http_date(t)
            );
        }
        assert_eq!(
            http_date(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "Tue, 29 Feb 2000 00:00:00 GMT"
        );
        // Obsolete formats and junk are ignored, not misread.
        for bad in [
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
            "Sun, 06 Nov 1994 08:49:37 PST",
            "Sun, 32 Nov 1994 08:49:37 GMT",
            "",
        ] {
            assert_eq!(parse_http_date(bad), None, "{bad}");
        }
    }

    #[test]
    fn answers_not_modified_for_a_fresh_if_modified_since() {
        let dir = std::env::temp_dir().join(format!("rhs-ims-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.css"), "body{}").unwrap();

        let first = serve_static(&dir, "/a.css", None, None, false, None);
        let last_modified = first
            .headers
            .iter()
            .find_map(|h| h.strip_prefix("Last-Modified: "))
            .expect("a Last-Modified header")
            .to_string();
        let ims = |since: &str| serve_static(&dir, "/a.css", None, None, false, Some(since)).status;

        assert_eq!(ims(&last_modified), 304, "unchanged since that date");
        assert_eq!(ims("Fri, 31 Dec 9999 23:59:59 GMT"), 304);
        assert_eq!(ims("Thu, 01 Jan 1970 00:00:00 GMT"), 200, "changed since");
        assert_eq!(ims("not a date"), 200, "unparseable: ignored");
        // If-None-Match wins when both are sent: a stale ETag means 200, even
        // with a fresh date.
        let both = serve_static(
            &dir,
            "/a.css",
            None,
            Some("\"old\""),
            false,
            Some(&last_modified),
        );
        assert_eq!(both.status, 200);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn answers_not_modified_for_a_cached_etag() {
        let dir = std::env::temp_dir().join(format!("rhs-etag-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.js"), b"let x = 1;").unwrap();

        let first = serve_static(&dir, "/a.js", None, None, false, None);
        assert_eq!(first.status, 200);
        let etag = first
            .headers
            .iter()
            .find_map(|h| h.strip_prefix("ETag: "))
            .expect("an ETag header")
            .to_string();

        // Same version cached: 304 with no body, and the ETag again.
        let again = serve_static(&dir, "/a.js", None, Some(&etag), false, None);
        assert_eq!((again.status, again.body.len()), (304, 0));
        assert!(again.headers.iter().any(|h| *h == format!("ETag: {etag}")));
        // Listed among others, weak, or *: still a match.
        assert_eq!(
            serve_static(
                &dir,
                "/a.js",
                None,
                Some(&format!("\"x\", W/{etag}")),
                false,
                None
            )
            .status,
            304
        );
        assert_eq!(
            serve_static(&dir, "/a.js", None, Some("*"), false, None).status,
            304
        );
        // A different version: the whole file.
        assert_eq!(
            serve_static(&dir, "/a.js", None, Some("\"old\""), false, None).status,
            200
        );

        // Changing the file changes the ETag.
        std::fs::write(dir.join("a.js"), b"let x = 22;").unwrap();
        assert_eq!(
            serve_static(&dir, "/a.js", None, Some(&etag), false, None).status,
            200
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn serves_precompressed_gzip_when_accepted() {
        let dir = std::env::temp_dir().join(format!("rhs-gzip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.js"), b"plain plain plain").unwrap();
        std::fs::write(dir.join("a.js.gz"), b"GZ").unwrap();
        std::fs::write(dir.join("b.js"), b"no gz here").unwrap();
        let has = |r: &Response, h: &str| r.headers.iter().any(|x| x == h);

        let gz = serve_static(&dir, "/a.js", None, None, true, None);
        assert_eq!((gz.status, gz.body.len()), (200, 2));
        assert_eq!(gz.content_type, "text/javascript; charset=utf-8");
        assert!(has(&gz, "Content-Encoding: gzip") && has(&gz, "Vary: Accept-Encoding"));

        let plain = serve_static(&dir, "/a.js", None, None, false, None);
        assert_eq!((plain.status, plain.body.len()), (200, 17));
        assert!(!has(&plain, "Content-Encoding: gzip") && has(&plain, "Vary: Accept-Encoding"));

        // The two versions have different ETags.
        let etag = |r: &Response| r.headers.iter().find(|h| h.starts_with("ETag")).cloned();
        assert_ne!(etag(&gz), etag(&plain));

        // Ranges always get the original bytes.
        let part = serve_static(&dir, "/a.js", Some("bytes=0-4"), None, true, None);
        assert_eq!(part.status, 206);
        assert!(!has(&part, "Content-Encoding: gzip"));

        // No .gz beside the file: the original, with no Vary.
        let b = serve_static(&dir, "/b.js", None, None, true, None);
        assert!(!has(&b, "Content-Encoding: gzip") && !has(&b, "Vary: Accept-Encoding"));

        // A .gz older than the original (left over after an edit) is ignored.
        std::fs::write(dir.join("c.js"), b"edited").unwrap();
        std::fs::write(dir.join("c.js.gz"), b"OLD").unwrap();
        let an_hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        File::options()
            .write(true)
            .open(dir.join("c.js.gz"))
            .unwrap()
            .set_modified(an_hour_ago)
            .unwrap();
        let c = serve_static(&dir, "/c.js", None, None, true, None);
        assert_eq!(c.body.len(), 6);
        assert!(!has(&c, "Content-Encoding: gzip"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn uses_the_sites_404_page() {
        let dir = std::env::temp_dir().join(format!("rhs-404-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let plain = serve_static(&dir, "/missing", None, None, false, None);
        assert_eq!(
            (plain.status, plain.content_type),
            (404, "text/plain; charset=utf-8")
        );

        std::fs::write(dir.join("404.html"), b"<h1>Lost?</h1>").unwrap();
        let page = serve_static(&dir, "/missing", None, None, false, None);
        assert_eq!(
            (page.status, page.content_type),
            (404, "text/html; charset=utf-8")
        );
        assert_eq!(page.body.len(), 14);
        // Rejected paths get it too.
        assert_eq!(
            serve_static(&dir, "/../secret", None, None, false, None)
                .body
                .len(),
            14
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_accept_encoding() {
        assert!(accepts_encoding("gzip, deflate, br", "gzip"));
        assert!(accepts_encoding("br;q=1.0, GZIP;q=0.5", "gzip"));
        assert!(accepts_encoding("*", "gzip"));
        assert!(!accepts_encoding("gzip;q=0", "gzip"));
        assert!(!accepts_encoding("br, deflate", "gzip"));
        assert!(!accepts_encoding("", "gzip"));
    }

    #[test]
    fn reads_logging_headers() {
        let req = "GET / HTTP/1.1\r\nUser-Agent:  Mozilla/5.0 \r\nReferer: https://www.linkedin.com/\r\nX-Forwarded-For: 1.2.3.4, 10.0.0.9\r\n\r\n";
        let head = read_head(io::Cursor::new(req)).unwrap().unwrap();
        assert_eq!(head.user_agent.as_deref(), Some("Mozilla/5.0"));
        assert_eq!(head.referer.as_deref(), Some("https://www.linkedin.com/"));
        assert_eq!(head.forwarded_tail, ["1.2.3.4", "10.0.0.9"]);

        // A long, made-up header can't push the load balancer's entry out.
        let spoof = format!(
            "GET / HTTP/1.1\r\nX-Forwarded-For: {}203.0.113.7\r\n\r\n",
            "6.6.6.6, ".repeat(100)
        );
        let head = read_head(io::Cursor::new(spoof)).unwrap().unwrap();
        assert_eq!(
            head.forwarded_tail.last().map(String::as_str),
            Some("203.0.113.7")
        );
        assert_eq!(head.forwarded_tail.len(), MAX_PROXY_HOPS);

        // Long values are cut, on a character boundary.
        let long = format!("GET / HTTP/1.1\r\nUser-Agent: {}\r\n\r\n", "é".repeat(400));
        let head = read_head(io::Cursor::new(long)).unwrap().unwrap();
        let ua = head.user_agent.unwrap();
        assert!(ua.len() <= MAX_LOGGED_HEADER && ua.chars().all(|c| c == 'é'));
    }

    #[test]
    fn wakes_accept_on_loopback_for_wildcard_listeners() {
        let at = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
        assert_eq!(wake_address(at("0.0.0.0:8080")), at("127.0.0.1:8080"));
        assert_eq!(wake_address(at("[::]:8080")), at("[::1]:8080"));
        assert_eq!(wake_address(at("10.0.0.5:80")), at("10.0.0.5:80"));
    }

    #[test]
    fn redirects_www_to_the_canonical_host() {
        let c = Some("example.com");
        let to = |host, target| www_redirect(Some(host), c, target);
        assert_eq!(
            to("www.example.com", "/blog/?x=1"),
            Some("https://example.com/blog/?x=1".into())
        );
        assert_eq!(
            to("WWW.Example.com:443", "/"),
            Some("https://example.com/".into())
        );
        assert_eq!(
            to("www.example.com.", "/"),
            Some("https://example.com/".into())
        );
        // Everything else is served as usual.
        assert_eq!(to("example.com", "/"), None);
        assert_eq!(to("172.26.0.5:8080", "/"), None); // a health check
        assert_eq!(to("www.other.com", "/"), None);
        assert_eq!(to("www.example.com.evil.com", "/"), None);
        assert_eq!(to("www.example.com", "*"), None);
        assert_eq!(www_redirect(None, c, "/"), None);
        assert_eq!(www_redirect(Some("www.example.com"), None, "/"), None);
    }

    #[test]
    fn client_is_the_entry_the_proxies_vouch_for() {
        let tail = |v: &str| forwarded_tail(v);
        let peer = Some("10.0.0.1:5000".parse().unwrap());
        // One proxy (the load balancer): the client can put anything first;
        // the load balancer's entry is the last.
        assert_eq!(
            client_addr(&tail("6.6.6.6, 203.0.113.7"), 1, peer),
            "203.0.113.7"
        );
        // Two proxies (Cloudflare, then the load balancer): Cloudflare's entry
        // is the visitor, the last one is Cloudflare's own address.
        let via_cf = tail("6.6.6.6, 203.0.113.7, 172.70.1.1");
        assert_eq!(client_addr(&via_cf, 2, peer), "203.0.113.7");
        // A request that skipped Cloudflare has only the load balancer's entry.
        assert_eq!(client_addr(&tail("203.0.113.7"), 2, peer), "203.0.113.7");
        // No header, or an empty one: the TCP peer.
        assert_eq!(client_addr(&tail(" "), 1, peer), "10.0.0.1");
        assert_eq!(client_addr(&[], 1, peer), "10.0.0.1");
        assert_eq!(client_addr(&[], 1, None), "-");
        assert!(tail("1.2.3.4, ").is_empty());
    }

    #[test]
    fn reads_if_none_match() {
        let req = "GET / HTTP/1.1\r\nIf-None-Match: \"abc\"\r\n\r\n";
        let head = read_head(io::Cursor::new(req)).unwrap().unwrap();
        assert_eq!(head.if_none_match.as_deref(), Some("\"abc\""));
    }

    #[test]
    fn serves_partial_content() {
        let dir = std::env::temp_dir().join(format!("rhs-range-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.webm"), b"0123456789").unwrap();

        let full = serve_static(&dir, "/a.webm", None, None, false, None);
        assert_eq!((full.status, full.body.len()), (200, 10));
        assert_eq!(full.content_type, "audio/webm");

        let mut part = serve_static(&dir, "/a.webm", Some("bytes=2-5"), None, false, None);
        assert_eq!((part.status, part.body.len()), (206, 4));
        assert!(
            part.headers
                .iter()
                .any(|h| h == "Content-Range: bytes 2-5/10")
        );
        if let Body::File { file, start, len } = &mut part.body {
            let mut buf = String::new();
            file.seek(SeekFrom::Start(*start)).unwrap();
            file.take(*len).read_to_string(&mut buf).unwrap();
            assert_eq!(buf, "2345");
        } else {
            panic!("expected a file body");
        }

        assert_eq!(
            serve_static(&dir, "/a.webm", Some("bytes=50-"), None, false, None).status,
            416
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
