//! Optional trojan tunnel for `so.gitee.com` widget requests.
//!
//! The production container cannot reliably reach the widget directly: the
//! same host returns a WAF challenge to the normal clients.  The original
//! Python scanner therefore carried the real TLS session to `so.gitee.com`
//! through a trojan node using the `ssl.wrap_bio` shape.  This module is the
//! Rust transport equivalent.
//!
//! The tunnel is inert unless both `GITEE_WIDGET_TUNNEL` (server:port[:sni])
//! and `GITEE_WIDGET_TUNNEL_SECRET` are set.  It only carries widget requests;
//! the token is never attached.

use std::env;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::OnceLock;
use std::time::Duration;

use native_tls::TlsConnector as NativeTlsConnector;
use sha2::{Digest, Sha224};
use url::form_urlencoded;

use crate::widget::WidgetQuery;

const CRLF: &[u8] = b"\r\n";
const WIDGET_HOST: &str = "so.gitee.com";
const WIDGET_PATH: &str = "/v1/search/widget/wong1slagnlmzwvsu5ya";

static PROCESS_TUNNEL: OnceLock<Option<WidgetTunnel>> = OnceLock::new();

/// Return the process-wide tunnel instance, initializing it once from env.
pub fn global_widget_tunnel(timeout: Duration) -> Option<WidgetTunnel> {
    PROCESS_TUNNEL
        .get_or_init(|| match WidgetTunnel::from_env(timeout) {
            Ok(tunnel) => tunnel,
            Err(error) => {
                tracing::warn!(%error, "Gitee widget tunnel configuration is invalid");
                None
            }
        })
        .clone()
}

/// A trojan node configuration.
#[derive(Clone, PartialEq, Eq)]
pub struct TunnelConfig {
    /// Node host.
    pub server: String,
    /// Node port.
    pub port: u16,
    /// TLS SNI presented to the node.
    pub sni: String,
    /// Trojan secret. Never logged.
    pub secret: String,
}

impl fmt::Debug for TunnelConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TunnelConfig")
            .field("server", &self.server)
            .field("port", &self.port)
            .field("sni", &self.sni)
            .field("secret", &"***")
            .finish()
    }
}

impl TunnelConfig {
    /// Read the tunnel configuration from the process environment.
    pub fn from_env() -> Result<Option<Self>, String> {
        let spec = env::var("GITEE_WIDGET_TUNNEL").unwrap_or_default();
        let secret = env::var("GITEE_WIDGET_TUNNEL_SECRET").unwrap_or_default();
        if spec.trim().is_empty() || secret.is_empty() {
            return Ok(None);
        }
        let parts: Vec<&str> = spec.trim().split(':').collect();
        let (server, port_text, sni) = match parts.as_slice() {
            [server, port] => (*server, *port, *server),
            [server, port, sni] if !sni.is_empty() => (*server, *port, *sni),
            _ => {
                return Err(format!(
                    "GITEE_WIDGET_TUNNEL must be server:port[:sni], got {spec:?}"
                ));
            }
        };
        let port = port_text
            .parse::<u16>()
            .map_err(|_| format!("bad port in GITEE_WIDGET_TUNNEL: {port_text:?}"))?;
        if port == 0 || server.is_empty() {
            return Err("GITEE_WIDGET_TUNNEL server and port must be non-empty".to_owned());
        }
        Ok(Some(Self {
            server: server.to_owned(),
            port,
            sni: sni.to_owned(),
            secret,
        }))
    }
}

/// One request transport through a trojan node.
#[derive(Clone)]
pub struct WidgetTunnel {
    config: TunnelConfig,
    timeout: Duration,
}

impl fmt::Debug for WidgetTunnel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WidgetTunnel")
            .field("config", &self.config)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl WidgetTunnel {
    /// Build a tunnel transport.
    pub fn new(config: TunnelConfig, timeout: Duration) -> Self {
        Self { config, timeout }
    }

    /// Build from environment, or return `None` when unconfigured.
    pub fn from_env(timeout: Duration) -> Result<Option<Self>, String> {
        Ok(TunnelConfig::from_env()?.map(|config| Self::new(config, timeout)))
    }

    /// Fetch one widget page and return the raw JSON body.
    pub async fn fetch(&self, query: &WidgetQuery) -> Result<Vec<u8>, String> {
        let (from, size) = query
            .resolve()
            .map_err(|error| format!("invalid widget query: {error}"))?;
        let encoded = form_urlencoded::Serializer::new(String::new())
            .append_pair("query", &query.query_id.to_string())
            .append_pair("q", &query.query)
            .append_pair("from", &from.to_string())
            .append_pair("size", &size.to_string())
            .append_pair("sort_by_f", &query.sort_by_f)
            .finish();
        let path = format!("{WIDGET_PATH}?{encoded}");
        let config = self.config.clone();
        let timeout = self.timeout;
        // native-tls is a blocking API; a direct call would block a Tokio
        // worker and make timeout cancellation ineffective.
        let task = tokio::task::spawn_blocking(move || fetch_blocking(&config, &path, timeout));
        match tokio::time::timeout(timeout + Duration::from_secs(2), task).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => Err(format!("tunnel worker failed: {error}")),
            Err(_) => Err("tunnel worker timed out".to_owned()),
        }
    }
}

fn fetch_blocking(config: &TunnelConfig, path: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    let address = (config.server.as_str(), config.port)
        .to_socket_addrs()
        .map_err(|error| format!("tunnel DNS failed: {error}"))?
        .next()
        .ok_or_else(|| "tunnel DNS returned no address".to_owned())?;
    let tcp = TcpStream::connect_timeout(&address, timeout)
        .map_err(|error| format!("tunnel connect failed: {error}"))?;
    tcp.set_read_timeout(Some(timeout))
        .map_err(|error| format!("tunnel read timeout setup failed: {error}"))?;
    tcp.set_write_timeout(Some(timeout))
        .map_err(|error| format!("tunnel write timeout setup failed: {error}"))?;

    let outer = NativeTlsConnector::builder()
        .danger_accept_invalid_certs(true)
        .danger_accept_invalid_hostnames(true)
        .build()
        .map_err(|error| format!("tunnel outer TLS setup failed: {error}"))?;
    let mut outer = outer
        .connect(&config.sni, tcp)
        .map_err(|error| format!("tunnel outer TLS handshake failed: {error}"))?;
    outer
        .write_all(&handshake_bytes(&config.secret, WIDGET_HOST, 443))
        .map_err(|error| format!("tunnel preamble failed: {error}"))?;
    outer
        .flush()
        .map_err(|error| format!("tunnel preamble flush failed: {error}"))?;

    let inner =
        NativeTlsConnector::new().map_err(|error| format!("widget TLS setup failed: {error}"))?;
    let mut tls = inner
        .connect(WIDGET_HOST, outer)
        .map_err(|error| format!("widget TLS handshake failed: {error}"))?;
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {WIDGET_HOST}\r\nAccept: application/json\r\n\
         Referer: https://so.gitee.com/\r\nUser-Agent: Mozilla/5.0\r\n\
         userid: gitee-key-scan\r\nConnection: close\r\n\r\n"
    );
    tls.write_all(request.as_bytes())
        .map_err(|error| format!("tunnel request failed: {error}"))?;
    tls.flush()
        .map_err(|error| format!("tunnel request flush failed: {error}"))?;

    let mut raw = Vec::new();
    tls.read_to_end(&mut raw)
        .map_err(|error| format!("tunnel response read failed: {error}"))?;
    let (status, body) = parse_response(&raw).map_err(|error| error.to_string())?;
    if status != 200 {
        return Err(format!(
            "widget tunnel returned HTTP {status}: {}",
            String::from_utf8_lossy(&body[..body.len().min(300)])
        ));
    }
    Ok(body)
}

/// The exact trojan CONNECT preamble for `host:port`.
pub fn handshake_bytes(secret: &str, host: &str, port: u16) -> Vec<u8> {
    let digest = Sha224::digest(secret.as_bytes());
    let mut out = Vec::with_capacity(64 + host.len());
    for byte in digest {
        out.extend_from_slice(format!("{byte:02x}").as_bytes());
    }
    out.extend_from_slice(CRLF);
    out.push(0x01);
    out.push(0x03);
    out.push(host.len() as u8);
    out.extend_from_slice(host.as_bytes());
    out.extend_from_slice(&port.to_be_bytes());
    out.extend_from_slice(CRLF);
    out
}

fn parse_response(raw: &[u8]) -> io::Result<(u16, Vec<u8>)> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no HTTP header terminator"))?;
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "HTTP headers are not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|value| value.parse::<u16>().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid HTTP status"))?;
    let mut chunked = false;
    let mut content_length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("transfer-encoding")
            && value.trim().eq_ignore_ascii_case("chunked")
        {
            chunked = true;
        }
        if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse::<usize>().ok();
        }
    }
    let body = &raw[split + 4..];
    let body = if chunked {
        decode_chunked(body)?
    } else if let Some(length) = content_length {
        body.get(..length).unwrap_or(body).to_vec()
    } else {
        body.to_vec()
    };
    Ok((status, body))
}

fn decode_chunked(mut body: &[u8]) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(line_end) = body.windows(2).position(|window| window == b"\r\n") else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated chunk header",
            ));
        };
        let size_text = std::str::from_utf8(&body[..line_end])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "chunk size is not UTF-8"))?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        let Some(chunk) = body.get(..size) else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated chunk body",
            ));
        };
        out.extend_from_slice(chunk);
        body = body.get(size + 2..).unwrap_or_default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trojan_preamble_has_the_documented_shape() {
        let bytes = handshake_bytes("secret", "so.gitee.com", 443);
        assert_eq!(&bytes[56..58], b"\r\n");
        assert_eq!(&bytes[58..60], &[0x01, 0x03]);
        assert_eq!(bytes[60] as usize, "so.gitee.com".len());
        assert_eq!(&bytes[61..73], b"so.gitee.com");
        assert_eq!(&bytes[73..75], &[0x01, 0xbb]);
        assert_eq!(&bytes[75..77], b"\r\n");
    }

    #[test]
    fn parses_chunked_http_body() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                    5\r\n{\"hi\"\r\n2\r\n}\n\r\n0\r\n\r\n";
        let (status, body) = parse_response(raw).expect("response");
        assert_eq!(status, 200);
        assert_eq!(body, b"{\"hi\"}\n");
    }
}
