//! Where the Rex server is, and opening WebSocket connections to it: a local Unix socket, or
//! HTTPS, as a Rex server with Tailscale on serves (`https://<device>.<tailnet>.ts.net`).
//! Tailscale itself decides who may connect, so no credentials are sent.

use anyhow::{Context, Result, bail};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::{self, pki_types::ServerName};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, http::HeaderValue};

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}
pub type Stream = Box<dyn Io>;

#[derive(Clone, Debug)]
pub enum Server {
    Unix(String),
    Https { host: String, port: u16 },
}

impl Server {
    /// The server named on the command line (`-S`), else `REX_SERVER`, else this machine's.
    ///
    /// Accepts `unix:///path`, a socket path, `https://host[:port]`, a host name, or a bare
    /// Tailscale device name such as `rex-mac`, which gets the tailnet's domain added
    /// because the server's certificate is for the full name.
    pub fn resolve(named: Option<&str>) -> Result<Self> {
        let named = named.map(str::to_owned).or_else(|| std::env::var("REX_SERVER").ok().filter(|s| !s.is_empty()));
        let Some(name) = named else {
            let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", unsafe { libc::getuid() }));
            return Ok(Server::Unix(format!("{runtime}/rex/server.sock")));
        };
        if let Some(path) = name.strip_prefix("unix://") {
            return Ok(Server::Unix(percent_decode(path)));
        }
        if name.starts_with('/') {
            return Ok(Server::Unix(name));
        }
        let rest = name.strip_prefix("https://").or_else(|| name.strip_prefix("wss://")).unwrap_or(&name);
        if name.starts_with("http://") || name.starts_with("ws://") || name.starts_with("tcp://") {
            bail!("{name}: only local sockets and https:// servers are supported");
        }
        let rest = rest.trim_end_matches('/');
        let (host, port) = match rest.rsplit_once(':') {
            Some((host, port)) => (host.to_owned(), port.parse().with_context(|| format!("bad port in {name}"))?),
            None => (rest.to_owned(), 443),
        };
        let host = if host.contains('.') { host } else { format!("{host}.{}", tailnet_domain()?) };
        Ok(Server::Https { host, port })
    }

    pub fn label(&self) -> Option<&str> {
        match self {
            Server::Unix(_) => None,
            Server::Https { host, .. } => Some(host.split('.').next().unwrap_or(host)),
        }
    }

    /// Opens a WebSocket to `path` (`/api/control` or `/api/data`) with `protocol`.
    pub async fn websocket(&self, path: &str, protocol: &'static str) -> Result<WebSocketStream<Stream>> {
        let (stream, url) = self.connect(path).await?;
        let mut request = url.into_client_request()?;
        request.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static(protocol));
        let (socket, _) = tokio_tungstenite::client_async(request, stream)
            .await
            .with_context(|| format!("{self}: WebSocket handshake failed"))?;
        Ok(socket)
    }

    /// A connected stream and the URL to ask for on it.
    pub async fn connect(&self, path: &str) -> Result<(Stream, String)> {
        match self {
            Server::Unix(socket) => {
                let stream = UnixStream::connect(socket).await.with_context(|| format!("{socket} (is the Rex server running?)"))?;
                Ok((Box::new(stream), format!("ws://localhost{path}")))
            }
            Server::Https { host, port } => {
                let tcp = TcpStream::connect((host.as_str(), *port)).await.with_context(|| format!("{host}:{port}"))?;
                tcp.set_nodelay(true)?;
                let tls = tls().connect(ServerName::try_from(host.clone())?, tcp).await.with_context(|| format!("{host}: TLS"))?;
                Ok((Box::new(tls), format!("wss://{host}:{port}{path}")))
            }
        }
    }
}

impl std::fmt::Display for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Server::Unix(path) => write!(f, "{path}"),
            Server::Https { host, port: 443 } => write!(f, "https://{host}"),
            Server::Https { host, port } => write!(f, "https://{host}:{port}"),
        }
    }
}

fn tls() -> TlsConnector {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    TlsConnector::from(Arc::new(config))
}

/// The tailnet's MagicDNS domain, such as `tail1234.ts.net`, from the local Tailscale.
fn tailnet_domain() -> Result<String> {
    let output = std::process::Command::new("tailscale")
        .args(["status", "--json"])
        .output()
        .context("a bare device name needs Tailscale (`tailscale status`); give the full name instead")?;
    let status: serde_json::Value = serde_json::from_slice(&output.stdout).context("reading `tailscale status --json`")?;
    status["MagicDNSSuffix"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .context("Tailscale reports no MagicDNS domain; give the server's full name")
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() + 1 {
            if let Some(byte) = text.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        let https = |name: &str| match Server::resolve(Some(name)).unwrap() {
            Server::Https { host, port } => format!("{host}:{port}"),
            other => panic!("{other}"),
        };
        assert_eq!(https("https://rex.example.ts.net"), "rex.example.ts.net:443");
        assert_eq!(https("rex.example.ts.net:8443"), "rex.example.ts.net:8443");
        assert!(matches!(Server::resolve(Some("unix:///run/a%20b/s.sock")).unwrap(), Server::Unix(p) if p == "/run/a b/s.sock"));
        assert!(Server::resolve(Some("http://x")).is_err());
    }
}
