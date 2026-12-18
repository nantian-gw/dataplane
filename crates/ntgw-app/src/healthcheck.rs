use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use ntgw_config::DataPlaneConfig;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const HEALTHCHECK_PATH: &str = "/livez";
const DEFAULT_ADMIN_ADDR: &str = "127.0.0.1:19080";
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HEAD_BYTES: usize = 8 * 1024;

pub(crate) fn resolve_admin_addr(config_path: &str) -> String {
    if let Ok(cfg) = DataPlaneConfig::load(config_path) {
        return cfg.admin_addr;
    }
    env_non_empty("NANTIAN_GW_ADMIN_ADDR").unwrap_or_else(|| DEFAULT_ADMIN_ADDR.to_string())
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) async fn run(admin_addr: &str) -> Result<()> {
    let addr = probe_addr(admin_addr)?;
    let status = timeout(PROBE_TIMEOUT, probe(addr))
        .await
        .map_err(|_| anyhow!("timed out probing {addr} at {HEALTHCHECK_PATH}"))??;
    if status == 200 {
        Ok(())
    } else {
        Err(anyhow!(
            "admin listener {addr} returned HTTP {status} for {HEALTHCHECK_PATH}"
        ))
    }
}

fn probe_addr(admin_addr: &str) -> Result<SocketAddr> {
    let mut addr: SocketAddr = admin_addr
        .parse()
        .with_context(|| format!("parsing admin_addr {admin_addr}"))?;
    if addr.ip().is_unspecified() {
        addr.set_ip(match addr.ip() {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::LOCALHOST),
        });
    }
    Ok(addr)
}

async fn probe(addr: SocketAddr) -> Result<u16> {
    let mut stream = TcpStream::connect(addr)
        .await
        .with_context(|| format!("connecting to admin listener {addr}"))?;
    let request =
        format!("GET {HEALTHCHECK_PATH} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;

    let mut response = Vec::new();
    let mut chunk = [0u8; 256];
    while response.len() < MAX_HEAD_BYTES {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..read]);
        if response.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    parse_status_code(&response)
}

fn parse_status_code(response: &[u8]) -> Result<u16> {
    let line_end = response
        .windows(2)
        .position(|window| window == b"\r\n")
        .unwrap_or(response.len());
    let status_line = std::str::from_utf8(&response[..line_end])
        .context("admin status line was not valid UTF-8")?;
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| anyhow!("malformed HTTP status line: {status_line:?}"))?;
    if !version.starts_with("HTTP/") {
        return Err(anyhow!("malformed HTTP status line: {status_line:?}"));
    }
    parts
        .next()
        .ok_or_else(|| anyhow!("malformed HTTP status line: {status_line:?}"))?
        .parse::<u16>()
        .with_context(|| format!("invalid HTTP status code in: {status_line:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn spawn_admin_stub(status_line: &'static str) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind admin stub");
        let addr = listener.local_addr().expect("admin stub addr");
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 512];
                let _ = stream.read(&mut request).await;
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        addr
    }

    #[test]
    fn probe_addr_maps_unspecified_addresses_to_loopback() {
        assert_eq!(
            probe_addr("0.0.0.0:19080").expect("ipv4 addr"),
            SocketAddr::from(([127, 0, 0, 1], 19080))
        );
        assert_eq!(
            probe_addr("[::]:19080").expect("ipv6 addr"),
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 19080))
        );
        assert_eq!(
            probe_addr("10.0.0.5:19080").expect("explicit addr"),
            SocketAddr::from(([10, 0, 0, 5], 19080))
        );
    }

    #[test]
    fn parse_status_code_reads_http_status_line() {
        assert_eq!(
            parse_status_code(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .expect("status code"),
            200
        );
        assert_eq!(
            parse_status_code(b"HTTP/1.1 503 Service Unavailable\r\n\r\n").expect("status code"),
            503
        );
        assert!(parse_status_code(b"").is_err());
        assert!(parse_status_code(b"NOTHTTP 200 OK\r\n\r\n").is_err());
    }

    #[tokio::test]
    async fn run_succeeds_when_admin_livez_returns_200() {
        let addr = spawn_admin_stub("200 OK").await;
        run(&addr.to_string()).await.expect("healthy probe");
    }

    #[tokio::test]
    async fn run_fails_when_admin_livez_returns_non_200() {
        let addr = spawn_admin_stub("503 Service Unavailable").await;
        assert!(run(&addr.to_string()).await.is_err());
    }

    #[tokio::test]
    async fn run_fails_when_admin_listener_is_unavailable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind temporary listener");
        let addr = listener.local_addr().expect("temporary addr");
        drop(listener);

        assert!(run(&addr.to_string()).await.is_err());
    }
}
