//! TLS transport against a throwaway listener: the handshake runs on the `ring` provider, the CA file
//! and the server name are honoured, a certificate that does not verify is a TLS error.

use std::io::Read;
use std::net::TcpListener;
use std::sync::Arc;
use std::thread;

use engine_drda::{Config, Connection, Error, TlsConfig};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// Starts a TLS listener with a fresh self-signed certificate for `localhost`; returns the port and
/// the certificate PEM. Each connection is accepted, the handshake finished, one read made, then dropped.
fn listener() -> (u16, String) {
    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let pem = certified.cert.pem();
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(certified.signing_key.serialize_der()));
    let config = ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certified.cert.der().clone()], key)
        .unwrap();
    let config = Arc::new(config);
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = socket.local_addr().unwrap().port();
    thread::spawn(move || {
        for tcp in socket.incoming().flatten() {
            let mut tls = StreamOwned::new(ServerConnection::new(config.clone()).unwrap(), tcp);
            let mut first = [0u8; 16];
            let _ = tls.read(&mut first); // completes the handshake, then the first request bytes
        }
    });
    (port, pem)
}

fn config(port: u16) -> Config {
    let mut c = Config::new("127.0.0.1", port, "TESTDB", "user", "secret");
    c.io_timeout = Some(std::time::Duration::from_secs(5));
    c
}

#[test]
fn handshake_succeeds_with_the_ca_file_and_server_name() {
    let (port, pem) = listener();
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, pem).unwrap();
    let mut c = config(port);
    c.tls = Some(TlsConfig { ca_file: Some(ca), server_name: Some("localhost".into()) });
    // the listener speaks no DRDA: it closes after the handshake, which is what the client then reports
    match Connection::connect(&c) {
        Err(Error::Closed) | Err(Error::Io(_)) => {}
        other => panic!("expected the connection to close after the TLS handshake, got {:?}", other.map(|_| ())),
    }
}

#[test]
fn a_certificate_that_does_not_verify_is_a_tls_error() {
    let (port, pem) = listener();
    // right CA, wrong name
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("ca.pem");
    std::fs::write(&ca, &pem).unwrap();
    let mut c = config(port);
    c.tls = Some(TlsConfig { ca_file: Some(ca), server_name: Some("db.example.invalid".into()) });
    assert!(matches!(Connection::connect(&c), Err(Error::Tls(_))));
    // right name, but the CA is not trusted (a different certificate)
    let (_, other_pem) = listener();
    let ca = dir.path().join("other.pem");
    std::fs::write(&ca, other_pem).unwrap();
    let mut c = config(port);
    c.tls = Some(TlsConfig { ca_file: Some(ca), server_name: Some("localhost".into()) });
    assert!(matches!(Connection::connect(&c), Err(Error::Tls(_))));
}

#[test]
fn bad_ca_files_are_configuration_errors() {
    let (port, _) = listener();
    let dir = tempfile::tempdir().unwrap();
    let mut c = config(port);
    c.tls = Some(TlsConfig { ca_file: Some(dir.path().join("missing.pem")), server_name: None });
    assert!(matches!(Connection::connect(&c), Err(Error::Config(_))));
    let empty = dir.path().join("empty.pem");
    std::fs::write(&empty, "not a certificate").unwrap();
    c.tls = Some(TlsConfig { ca_file: Some(empty), server_name: None });
    assert!(matches!(Connection::connect(&c), Err(Error::Config(_))));
}
