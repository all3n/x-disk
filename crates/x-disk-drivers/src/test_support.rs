//! Wire-level servers for the driver tests.

use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Answers a request, given as `METHOD /target?query`, with a body, or hangs up on it without
/// a word.
pub(crate) type Answer = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Serves HTTP on an address of this machine and returns the address.
pub(crate) async fn serve(answer: Answer) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let answer = Arc::clone(&answer);
            tokio::spawn(async move { talk(socket, answer).await });
        }
    });
    base
}

/// An address nothing listens on: a request to it is refused before it leaves the machine.
pub(crate) async fn refused_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}")
}

/// Answers the requests of one connection until one of them is to be hung up on.
async fn talk(mut socket: TcpStream, answer: Answer) {
    while let Some(request) = read_request(&mut socket).await {
        let Some(body) = answer(&request) else {
            return;
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        if socket.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// Reads one whole request off the wire and tells what was asked for. `None` when the client
/// is gone or says nothing sensible.
async fn read_request(socket: &mut TcpStream) -> Option<String> {
    let mut wire = Vec::new();
    let mut buf = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = wire.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let read = socket.read(&mut buf).await.ok()?;
        if read == 0 || wire.len() > 64 * 1024 {
            return None;
        }
        wire.extend_from_slice(&buf[..read]);
    };
    let head = String::from_utf8_lossy(&wire[..head_end]).into_owned();
    let lowered = head.to_ascii_lowercase();
    let body_len = lowered
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    while wire.len() < head_end + body_len {
        let read = socket.read(&mut buf).await.ok()?;
        if read == 0 {
            return None;
        }
        wire.extend_from_slice(&buf[..read]);
    }
    let mut words = head.split_whitespace();
    Some(format!("{} {}", words.next()?, words.next()?))
}
