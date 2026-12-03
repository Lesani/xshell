//! Prints the TLS key exchange group that the Relay client's default TLS configuration
//! ([`default_tls`]) negotiates with `host:443`, and, for a Cloudflare host, the server's own
//! view from `/cdn-cgi/trace` (its `kex=` line).
//!
//!     cargo run -p xshell-protocol --features relay-client --example tls_group -- get.xshell.sh
//!
//! It refuses the Hosted Relay: tests never use it.

use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;
use xshell_protocol::ring::relay::transport::default_tls;

fn main() {
    let host = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "pq.cloudflareresearch.com".to_string());
    if host.contains("relay.xshell.sh") || host.contains("xshell-relay-hosted") {
        eprintln!("tls_group: refusing the Hosted Relay ({host})");
        std::process::exit(2);
    }
    let cfg = default_tls().expect("default TLS configuration");
    let offered: Vec<String> = cfg
        .crypto_provider()
        .kx_groups
        .iter()
        .map(|g| format!("{:?}", g.name()))
        .collect();
    println!("offered:    {}", offered.join(", "));

    let tcp = TcpStream::connect((host.as_str(), 443)).expect("connect");
    tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let name = ServerName::try_from(host.clone()).expect("server name");
    let conn = ClientConnection::new(cfg, name).expect("client connection");
    let mut tls = StreamOwned::new(conn, tcp);
    while tls.conn.is_handshaking() {
        tls.conn.complete_io(&mut tls.sock).expect("TLS handshake");
    }
    let c = &tls.conn;
    println!("host:       {host}");
    println!("version:    {:?}", c.protocol_version().unwrap());
    println!(
        "suite:      {:?}",
        c.negotiated_cipher_suite().unwrap().suite()
    );
    println!(
        "group:      {:?}",
        c.negotiated_key_exchange_group().unwrap().name()
    );
    println!("handshake:  {:?}", c.handshake_kind().unwrap());

    let req = format!(
        "GET /cdn-cgi/trace HTTP/1.1\r\nHost: {host}\r\nUser-Agent: xshell-tls-group\r\nConnection: close\r\n\r\n"
    );
    tls.write_all(req.as_bytes()).expect("request");
    let mut body = Vec::new();
    let _ = tls.read_to_end(&mut body);
    let body = String::from_utf8_lossy(&body);
    match body.lines().find(|l| l.starts_with("kex=")) {
        Some(kex) => println!("server:     {kex}"),
        None => println!("server:     (no /cdn-cgi/trace kex line)"),
    }
}
