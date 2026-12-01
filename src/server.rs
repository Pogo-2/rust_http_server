use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

use tracing::{error, info, warn};

use crate::config::Config;

/// Start the server and handle connections until the process exits.
///
/// This is a minimal std-only placeholder: it answers every request with a
/// plain-text "hello". Static file / WebAssembly serving will be added later.
pub fn run(config: &Config) -> std::io::Result<()> {
    let listener = TcpListener::bind(&config.addr)?;
    info!(addr = %config.addr, "listening on http://{}", config.addr);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(e) = handle_connection(stream) {
                    warn!(error = %e, "connection error");
                }
            }
            Err(e) => error!(error = %e, "accept error"),
        }
    }
    Ok(())
}

fn handle_connection(mut stream: TcpStream) -> std::io::Result<()> {
    let peer = stream.peer_addr().ok();
    let mut reader = BufReader::new(&stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("-");
    let path = parts.next().unwrap_or("-");
    info!(method, path, peer = ?peer, status = 200, "request");

    let body = "Hello from rust_http_server\n";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}
