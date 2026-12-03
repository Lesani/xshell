//! Dialing a Relay: TCP, TLS through rustls (aws-lc-rs provider, webpki roots unless the caller
//! brings its own `ClientConfig`), then the WebSocket upgrade through tungstenite. The stream
//! runs in one of two modes: blocking with an absolute deadline (dialing, the handshake,
//! authentication) or non-blocking under the IO loop's `poll`.

use super::super::url::RelayUrl;
use super::super::RingError;
use super::wire::MAX_FRAME;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Instant;
use tungstenite::client::IntoClientRequest;
use tungstenite::handshake::HandshakeError;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::WebSocket;

/// The default TLS configuration: rustls with the aws-lc-rs provider and the Mozilla roots.
/// Its key exchange offers the post-quantum hybrid X25519MLKEM768 first and classical X25519
/// next, so a server without ML-KEM still negotiates X25519.
pub fn default_tls() -> Result<Arc<ClientConfig>, RingError> {
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let cfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| RingError::Connect(e.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(Arc::new(cfg))
}

/// A TCP stream that, while it has a deadline, blocks at most until then and fails with
/// `TimedOut` after; without one it is whatever mode the socket is in.
pub(crate) struct Sock {
    tcp: TcpStream,
    deadline: Option<Instant>,
    budget: Budget,
}

/// A cap on bytes read from the operating system; reads past it report `WouldBlock`. It sits
/// under rustls, so TLS records that carry no plaintext (empty application data, key
/// updates) count against it too, and rustls keeps its state across the `WouldBlock`.
#[derive(Default)]
struct Budget {
    left: Option<usize>,
    spent: bool,
}

impl Sock {
    fn remaining(&self) -> io::Result<Option<std::time::Duration>> {
        match self.deadline {
            None => Ok(None),
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    Err(io::ErrorKind::TimedOut.into())
                } else {
                    Ok(Some(left))
                }
            }
        }
    }
}

impl Read for Sock {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let buf = match self.budget.left {
            Some(0) => {
                self.budget.spent = true;
                return Err(io::ErrorKind::WouldBlock.into());
            }
            Some(n) => {
                let len = buf.len().min(n);
                &mut buf[..len]
            }
            None => buf,
        };
        if let Some(left) = self.remaining()? {
            self.tcp.set_read_timeout(Some(left))?;
        }
        let n = self.tcp.read(buf)?;
        if let Some(left) = &mut self.budget.left {
            *left -= n;
        }
        Ok(n)
    }
}

impl Write for Sock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(left) = self.remaining()? {
            self.tcp.set_write_timeout(Some(left))?;
        }
        self.tcp.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

/// A connection to a Relay, with or without TLS.
pub(crate) struct Conn {
    stream: Stream,
}

enum Stream {
    Plain(Sock),
    Tls(Box<StreamOwned<ClientConnection, Sock>>),
}

impl Conn {
    fn sock(&self) -> &Sock {
        match &self.stream {
            Stream::Plain(s) => s,
            Stream::Tls(t) => &t.sock,
        }
    }

    fn sock_mut(&mut self) -> &mut Sock {
        match &mut self.stream {
            Stream::Plain(s) => s,
            Stream::Tls(t) => &mut t.sock,
        }
    }

    /// Caps the bytes the next reads may take from the socket (`None`: no cap).
    pub(crate) fn set_read_budget(&mut self, budget: Option<usize>) {
        self.sock_mut().budget = Budget {
            left: budget,
            spent: false,
        };
    }

    /// Whether a read hit the cap since it was set.
    pub(crate) fn read_budget_spent(&self) -> bool {
        self.sock().budget.spent
    }

    pub(crate) fn tcp(&self) -> &TcpStream {
        &self.sock().tcp
    }

    /// Blocking until `deadline`.
    #[cfg_attr(not(feature = "test-relay"), allow(dead_code))] // the contract's raw connections
    pub(crate) fn set_deadline(&mut self, deadline: Instant) -> io::Result<()> {
        let s = self.sock_mut();
        s.tcp.set_nonblocking(false)?;
        s.deadline = Some(deadline);
        Ok(())
    }

    /// Non-blocking, for the IO loop.
    pub(crate) fn set_nonblocking(&mut self) -> io::Result<()> {
        let s = self.sock_mut();
        s.deadline = None;
        s.tcp.set_read_timeout(None)?;
        s.tcp.set_write_timeout(None)?;
        s.tcp.set_nonblocking(true)
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.stream {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(t) => t.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.stream {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(t) => t.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.stream {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(t) => t.flush(),
        }
    }
}

pub(crate) fn ws_config(write_buffer_max: usize) -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME))
        // Small reads, so the per-turn read budget is meaningful.
        .read_buffer_size(16 * 1024)
        // Write through at once; buffer only what the socket refuses, up to the cap.
        .write_buffer_size(0)
        .max_write_buffer_size(write_buffer_max.max(MAX_FRAME + 1024))
}

pub(crate) fn is_would_block(e: &io::Error) -> bool {
    // Windows reports an expired socket timeout as TimedOut, Unix as WouldBlock.
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn connect_tcp(url: &RelayUrl, deadline: Instant) -> Result<TcpStream, RingError> {
    let addrs: Vec<SocketAddr> = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|e| RingError::Connect(format!("resolving {}: {e}", url.host)))?
        .collect();
    let mut last = RingError::Connect(format!("{} has no address", url.host));
    for addr in addrs {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(RingError::Timeout);
        }
        match TcpStream::connect_timeout(&addr, left) {
            Ok(tcp) => {
                let _ = tcp.set_nodelay(true);
                return Ok(tcp);
            }
            Err(e) => last = RingError::Connect(format!("{addr}: {e}")),
        }
    }
    Err(last)
}

/// Dials `endpoint` on `url`'s host, blocking until `deadline` at most. The returned socket
/// still has the deadline set.
pub(crate) fn dial(
    url: &RelayUrl,
    endpoint: &str,
    tls: Option<Arc<ClientConfig>>,
    deadline: Instant,
    write_buffer_max: usize,
) -> Result<WebSocket<Conn>, RingError> {
    dial_with_headers(url, endpoint, &[], tls, deadline, write_buffer_max)
}

/// [`dial`], with extra request headers.
pub(crate) fn dial_with_headers(
    url: &RelayUrl,
    endpoint: &str,
    headers: &[(&str, &str)],
    tls: Option<Arc<ClientConfig>>,
    deadline: Instant,
    write_buffer_max: usize,
) -> Result<WebSocket<Conn>, RingError> {
    dial_mapped(
        url,
        endpoint,
        headers,
        tls,
        deadline,
        write_buffer_max,
        map_ws_error,
    )
    .map_err(|e| match e {
        DialFailure::Ring(e) => e,
        DialFailure::RateLimited => unreachable!("dial maps HTTP answers to RingError"),
    })
}

/// Why a pairing slot could not be opened ([`dial_pair`]).
#[derive(Debug)]
pub(crate) enum DialFailure {
    /// The Relay answered HTTP 429 before the upgrade: too many pairing opens from this
    /// address in its sliding minute (#112).
    RateLimited,
    Ring(RingError),
}

/// [`dial`] for a pairing slot: the Relay's HTTP 429 is its own outcome, every other
/// failure is what [`dial`] gives.
pub(crate) fn dial_pair(
    url: &RelayUrl,
    endpoint: &str,
    tls: Option<Arc<ClientConfig>>,
    deadline: Instant,
    write_buffer_max: usize,
) -> Result<WebSocket<Conn>, DialFailure> {
    dial_mapped(
        url,
        endpoint,
        &[],
        tls,
        deadline,
        write_buffer_max,
        |e| match e {
            tungstenite::Error::Http(resp) if resp.status().as_u16() == 429 => {
                DialFailure::RateLimited
            }
            e => DialFailure::Ring(map_ws_error(e)),
        },
    )
}

/// The shared dial body; `ws` maps a failed WebSocket handshake.
fn dial_mapped<E: Into<DialFailure>>(
    url: &RelayUrl,
    endpoint: &str,
    headers: &[(&str, &str)],
    tls: Option<Arc<ClientConfig>>,
    deadline: Instant,
    write_buffer_max: usize,
    ws: impl Fn(tungstenite::Error) -> E,
) -> Result<WebSocket<Conn>, DialFailure> {
    dial_body(url, endpoint, headers, tls, deadline, write_buffer_max)
        .map_err(DialFailure::Ring)?
        .map_err(|e| ws(e).into())
}

/// Dials and upgrades; the outer error is local (TCP, TLS, request), the inner one the
/// WebSocket handshake's.
#[allow(clippy::type_complexity)]
fn dial_body(
    url: &RelayUrl,
    endpoint: &str,
    headers: &[(&str, &str)],
    tls: Option<Arc<ClientConfig>>,
    deadline: Instant,
    write_buffer_max: usize,
) -> Result<Result<WebSocket<Conn>, tungstenite::Error>, RingError> {
    let mut req = endpoint
        .into_client_request()
        .map_err(|e| RingError::Invalid(e.to_string()))?;
    for (name, value) in headers {
        let name = tungstenite::http::HeaderName::from_bytes(name.as_bytes())
            .map_err(|e| RingError::Invalid(e.to_string()))?;
        let value = tungstenite::http::HeaderValue::from_str(value)
            .map_err(|e| RingError::Invalid(e.to_string()))?;
        req.headers_mut().append(name, value);
    }
    let tcp = connect_tcp(url, deadline)?;
    let sock = Sock {
        tcp,
        deadline: Some(deadline),
        budget: Budget::default(),
    };
    let conn = if url.tls {
        let cfg = match tls {
            Some(c) => c,
            None => default_tls()?,
        };
        let name = ServerName::try_from(url.host.clone())
            .map_err(|e| RingError::Connect(format!("server name {}: {e}", url.host)))?;
        let tls =
            ClientConnection::new(cfg, name).map_err(|e| RingError::Connect(e.to_string()))?;
        Stream::Tls(Box::new(StreamOwned::new(tls, sock)))
    } else {
        Stream::Plain(sock)
    };
    let conn = Conn { stream: conn };
    let mut r =
        tungstenite::client::client_with_config(req, conn, Some(ws_config(write_buffer_max)));
    loop {
        match r {
            Ok((ws, _)) => return Ok(Ok(ws)),
            Err(HandshakeError::Interrupted(mid)) => r = mid.handshake(),
            Err(HandshakeError::Failure(e)) => return Ok(Err(e)),
        }
    }
}

impl From<RingError> for DialFailure {
    fn from(e: RingError) -> Self {
        DialFailure::Ring(e)
    }
}

pub(crate) fn map_ws_error(e: tungstenite::Error) -> RingError {
    match e {
        tungstenite::Error::Io(io) if io.kind() == io::ErrorKind::TimedOut => RingError::Timeout,
        tungstenite::Error::Http(resp) => {
            RingError::Connect(format!("relay answered HTTP {}", resp.status()))
        }
        other => RingError::Connect(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use rustls::crypto::SupportedKxGroup;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ClientConfig, ClientConnection, HandshakeKind, NamedGroup, ServerConfig};
    use rustls::{RootCertStore, ServerConnection};
    use std::sync::Arc;

    #[test]
    fn default_tls_offers_the_hybrid_group_first_and_x25519_next() {
        let cfg = super::default_tls().unwrap();
        let groups: Vec<NamedGroup> = cfg
            .crypto_provider()
            .kx_groups
            .iter()
            .map(|g| g.name())
            .collect();
        assert_eq!(
            groups[..2],
            [NamedGroup::X25519MLKEM768, NamedGroup::X25519]
        );
    }

    /// A full in-memory handshake: the client with `default_tls`'s provider, a server with
    /// aws-lc-rs and `server_groups` (all its defaults when `None`). Returns the negotiated
    /// group and the handshake kind, as each side sees them.
    fn handshake(
        server_groups: Option<Vec<&'static dyn SupportedKxGroup>>,
    ) -> (NamedGroup, NamedGroup, HandshakeKind) {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = CertificateDer::from(ck.cert.der().to_vec());
        let mut roots = RootCertStore::empty();
        roots.add(cert.clone()).unwrap();
        let provider = super::default_tls().unwrap().crypto_provider().clone();
        let client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut server_provider = rustls::crypto::aws_lc_rs::default_provider();
        if let Some(g) = server_groups {
            server_provider.kx_groups = g;
        }
        let key = PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der());
        let server = ServerConfig::builder_with_provider(Arc::new(server_provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert], PrivateKeyDer::Pkcs8(key))
            .unwrap();
        let mut c =
            ClientConnection::new(Arc::new(client), "localhost".try_into().unwrap()).unwrap();
        let mut s = ServerConnection::new(Arc::new(server)).unwrap();
        macro_rules! pump {
            ($from:expr, $to:expr) => {{
                let mut buf = Vec::new();
                while $from.wants_write() {
                    $from.write_tls(&mut buf).unwrap();
                }
                let mut rd = &buf[..];
                while !rd.is_empty() {
                    $to.read_tls(&mut rd).unwrap();
                    $to.process_new_packets().unwrap();
                }
            }};
        }
        for _ in 0..10 {
            if !c.is_handshaking() && !s.is_handshaking() {
                break;
            }
            pump!(c, s);
            pump!(s, c);
        }
        assert!(!c.is_handshaking() && !s.is_handshaking());
        (
            c.negotiated_key_exchange_group().unwrap().name(),
            s.negotiated_key_exchange_group().unwrap().name(),
            c.handshake_kind().unwrap(),
        )
    }

    #[test]
    fn a_post_quantum_server_negotiates_x25519mlkem768() {
        assert_eq!(
            handshake(None),
            (
                NamedGroup::X25519MLKEM768,
                NamedGroup::X25519MLKEM768,
                HandshakeKind::Full
            )
        );
    }

    #[test]
    fn a_classical_server_negotiates_x25519_without_a_retry() {
        let x25519 = rustls::crypto::aws_lc_rs::kx_group::X25519;
        assert_eq!(
            handshake(Some(vec![x25519])),
            (NamedGroup::X25519, NamedGroup::X25519, HandshakeKind::Full)
        );
    }
}
