use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

use crate::config::Config;

/// Start the server and handle connections until the process exits.
///
/// This is a minimal std-only placeholder: it answers every request with a
/// plain-text "hello". Static file / WebAssembly serving will be added later.
pub fn run(config: &Config) -> std::io::Result<()> {
    let listener = TcpListener::bind(&config.addr)?;
    println!("Listening on http://{}", config.addr);

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                if let Err(e) = handle_connection(stream) {
                    eprintln!("connection error: {e}");
                }
            }
            Err(e) => eprintln!("accept error: {e}"),
        }
    }
    Ok(())
}

fn handle_connection(mut stream: TcpStream) -> std::io::Result<()> {
    let mut reader = BufReader::new(&stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    println!("{}", request_line.trim_end());

    let body = "Hello from rust_http_server\n";
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}
