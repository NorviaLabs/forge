//! Reaching a sandboxed app the host offers: the app binds its own loopback
//! port (`SandboxPolicy::with_ingress` lets it, and nothing else), and Forge
//! asks that port whether the app answers yet.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The HTTP status `addr` answers `GET path` with, within `timeout`.
pub async fn http_status(addr: SocketAddr, path: &str, timeout: Duration) -> std::io::Result<u16> {
    if !path.starts_with('/') || path.chars().any(|c| c.is_control() || c == ' ') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("not a request path: {path:?}"),
        ));
    }
    let exchange = async {
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nUser-Agent: forge-web-check\r\n\
             Accept: */*\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        let mut head = Vec::new();
        let mut buf = [0u8; 256];
        while !head.windows(2).any(|pair| pair == b"\r\n") && head.len() < 1024 {
            let read = stream.read(&mut buf).await?;
            if read == 0 {
                break;
            }
            head.extend_from_slice(&buf[..read]);
        }
        parse_status(&head).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "not an HTTP answer")
        })
    };
    tokio::time::timeout(timeout, exchange)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "no answer in time"))?
}

/// `HTTP/1.x NNN ...` → `NNN`.
fn parse_status(head: &[u8]) -> Option<u16> {
    let line = head.split(|&b| b == b'\r').next()?;
    let line = std::str::from_utf8(line).ok()?;
    let mut parts = line.split(' ');
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    let code = parts.next()?;
    (code.len() == 3)
        .then(|| code.parse::<u16>().ok())
        .flatten()
        .filter(|code| (100..600).contains(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    async fn http_server(response: &'static [u8]) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0; 1024];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream.write_all(response).await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn the_status_of_an_answer_is_read() {
        let ok = http_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await;
        assert_eq!(
            http_status(ok, "/", Duration::from_secs(2)).await.unwrap(),
            200
        );
        let missing = http_server(b"HTTP/1.0 404 Not Found\r\n\r\n").await;
        assert_eq!(
            http_status(missing, "/x", Duration::from_secs(2))
                .await
                .unwrap(),
            404
        );
    }

    #[tokio::test]
    async fn no_answer_is_an_error_within_the_timeout() {
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap()
        };
        assert!(http_status(closed, "/", Duration::from_secs(2))
            .await
            .is_err());

        // Accepts and says nothing.
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = silent.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = silent.accept().await {
                held.push(stream);
            }
        });
        let started = std::time::Instant::now();
        assert!(http_status(addr, "/", Duration::from_millis(300))
            .await
            .is_err());
        assert!(started.elapsed() < Duration::from_secs(2));

        let garbage = http_server(b"SSH-2.0-OpenSSH\r\n").await;
        assert!(http_status(garbage, "/", Duration::from_secs(2))
            .await
            .is_err());
    }
}
