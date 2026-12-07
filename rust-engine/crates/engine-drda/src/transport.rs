//! The byte pipe under the protocol: a TCP socket, optionally wrapped in TLS (rustls, `ring` provider).
//!
//! Everything runs on the calling thread. The socket has a short read timeout (`POLL`); the waiting read
//! loops on it and looks at the interrupt flag and the overall deadline between polls, so another thread
//! can end a long wait by setting the flag (the cancel of a later phase), without closing the socket.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use crate::error::{Error, Result};

/// How often a waiting read looks at the interrupt flag.
const POLL: Duration = Duration::from_millis(100);

/// Connection settings.
#[derive(Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub user: String,
    pub password: String,
    /// `Some` connects over TLS (the server's SSL port).
    pub tls: Option<TlsConfig>,
    /// Limit for the TCP connect, per resolved address.
    pub connect_timeout: Duration,
    /// How long one wait for the server may last before the call fails with `Error::Timeout`.
    /// `None` waits for ever (the interrupt flag still ends the wait): a slow query is not an error.
    pub io_timeout: Option<Duration>,
    /// How the user id and password travel. See [`Security`].
    pub security: Security,
}

/// How the user id and password are sent to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Security {
    /// Inside TLS: in the clear, or encrypted when the server wants that. Outside TLS: encrypted only;
    /// fails when the server offers no encryption (use TLS or `Plain`: the password never goes in the
    /// clear on a plain socket unasked).
    #[default]
    Auto,
    /// User id and password in the clear (SECMEC 3). Fails when the server requires encryption.
    Plain,
    /// Encrypted user id and password (SECMEC 9: Diffie-Hellman exchange, AES-256). Never falls back to
    /// the clear: fails when the server does not offer it.
    Encrypted,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("user", &self.user)
            .field("password", &"<hidden>")
            .field("tls", &self.tls)
            .field("connect_timeout", &self.connect_timeout)
            .field("io_timeout", &self.io_timeout)
            .field("security", &self.security)
            .finish()
    }
}

impl Config {
    pub fn new(host: impl Into<String>, port: u16, database: impl Into<String>, user: impl Into<String>, password: impl Into<String>) -> Self {
        Config {
            host: host.into(),
            port,
            database: database.into(),
            user: user.into(),
            password: password.into(),
            tls: None,
            connect_timeout: Duration::from_secs(10),
            io_timeout: None,
            security: Security::Auto,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TlsConfig {
    /// PEM file with the CA certificate(s) to trust. `None` trusts the operating system's roots.
    pub ca_file: Option<PathBuf>,
    /// The name the certificate must carry. `None` uses the host of the connection.
    pub server_name: Option<String>,
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
}

impl Stream {
    fn tcp(&self) -> &TcpStream {
        match self {
            Stream::Plain(s) => s,
            Stream::Tls(s) => &s.sock,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

/// What the DSS reader needs from the pipe (a trait so the framing is testable on byte slices).
pub(crate) trait ByteSource {
    /// Appends exactly `n` bytes to `out`.
    fn read_into(&mut self, n: usize, out: &mut Vec<u8>) -> Result<()>;
    fn read_array<const N: usize>(&mut self) -> Result<[u8; N]>;
}

pub(crate) struct Transport {
    stream: Stream,
    /// Bytes read from the socket and not consumed yet: `buf[pos..]`.
    buf: Vec<u8>,
    pos: usize,
    interrupt: Arc<AtomicBool>,
    io_timeout: Option<Duration>,
}

impl Transport {
    pub(crate) fn connect(config: &Config) -> Result<Transport> {
        if config.host.is_empty() {
            return Err(Error::Config("no host".into()));
        }
        let addrs = (config.host.as_str(), config.port).to_socket_addrs()?;
        let mut last: Option<io::Error> = None;
        let mut tcp = None;
        for addr in addrs {
            match TcpStream::connect_timeout(&addr, config.connect_timeout) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let tcp = match tcp {
            Some(t) => t,
            None => {
                return Err(match last {
                    Some(e) if e.kind() == io::ErrorKind::TimedOut => Error::Timeout,
                    Some(e) => Error::Io(e),
                    None => Error::Config(format!("{} does not resolve to an address", config.host)),
                })
            }
        };
        tcp.set_nodelay(true)?;
        tcp.set_read_timeout(Some(POLL))?;
        tcp.set_write_timeout(config.io_timeout)?;
        let stream = match &config.tls {
            None => Stream::Plain(tcp),
            Some(tls) => {
                let name = tls.server_name.clone().unwrap_or_else(|| config.host.clone());
                let name = ServerName::try_from(name).map_err(|e| Error::Config(format!("TLS server name: {e}")))?;
                let conn = ClientConnection::new(tls_config(tls)?, name).map_err(|e| Error::Tls(e.to_string()))?;
                Stream::Tls(Box::new(StreamOwned::new(conn, tcp)))
            }
        };
        let mut transport = Transport {
            stream,
            buf: Vec::with_capacity(64 * 1024),
            pos: 0,
            interrupt: Arc::new(AtomicBool::new(false)),
            io_timeout: config.io_timeout,
        };
        if let Stream::Tls(s) = &mut transport.stream {
            // Finish the handshake now so a certificate problem is reported as one, not as the failure
            // of the first request.
            let deadline = Instant::now() + config.io_timeout.map_or(config.connect_timeout, |t| t.max(config.connect_timeout));
            while s.conn.is_handshaking() {
                match s.conn.complete_io(&mut s.sock) {
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                        if Instant::now() >= deadline {
                            return Err(Error::Timeout);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(Error::Tls(e.to_string())),
                }
            }
        }
        Ok(transport)
    }

    /// Changes how long one wait for the server may last (reads and writes); `None` waits for ever.
    pub(crate) fn set_io_timeout(&mut self, timeout: Option<Duration>) -> Result<()> {
        self.stream.tcp().set_write_timeout(timeout)?;
        self.io_timeout = timeout;
        Ok(())
    }

    /// The flag that ends a waiting read with `Error::Interrupted` when set.
    pub(crate) fn interrupt_flag(&self) -> Arc<AtomicBool> {
        self.interrupt.clone()
    }

    pub(crate) fn write_all(&mut self, data: &[u8]) -> Result<()> {
        loop {
            match self.stream.write_all(data).and_then(|_| self.stream.flush()) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return Err(Error::Timeout),
                Err(e) => return Err(Error::Io(e)),
            }
        }
    }

    /// Reads one more chunk from the socket into the buffer, waiting in `POLL` steps.
    fn fill(&mut self) -> Result<()> {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos > 64 * 1024 {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let started = Instant::now();
        let mut chunk = [0u8; 32 * 1024];
        loop {
            if self.interrupt.load(Ordering::Acquire) {
                return Err(Error::Interrupted);
            }
            match self.stream.read(&mut chunk) {
                Ok(0) => return Err(Error::Closed),
                Ok(n) => {
                    self.buf.extend_from_slice(&chunk[..n]);
                    return Ok(());
                }
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if self.io_timeout.is_some_and(|t| started.elapsed() >= t) {
                        return Err(Error::Timeout);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionAborted | io::ErrorKind::UnexpectedEof) => {
                    return Err(Error::Closed)
                }
                Err(e) => return Err(Error::Io(e)),
            }
        }
    }

}

impl ByteSource for Transport {
    fn read_into(&mut self, n: usize, out: &mut Vec<u8>) -> Result<()> {
        let mut need = n;
        while need > 0 {
            if self.pos == self.buf.len() {
                self.fill()?;
            }
            let take = need.min(self.buf.len() - self.pos);
            out.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            need -= take;
        }
        Ok(())
    }

    fn read_array<const N: usize>(&mut self) -> Result<[u8; N]> {
        while self.buf.len() - self.pos < N {
            self.fill()?;
        }
        let mut out = [0u8; N];
        out.copy_from_slice(&self.buf[self.pos..self.pos + N]);
        self.pos += N;
        Ok(out)
    }
}

impl Transport {
    /// Closes the socket (after an interrupt or a protocol error the stream is out of step).
    pub(crate) fn shutdown(&mut self) {
        let _ = self.stream.tcp().shutdown(std::net::Shutdown::Both);
    }
}

fn tls_config(tls: &TlsConfig) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    match &tls.ca_file {
        Some(path) => {
            let mut added = 0;
            for cert in CertificateDer::pem_file_iter(path).map_err(|e| Error::Config(format!("CA file {}: {e}", path.display())))? {
                let cert = cert.map_err(|e| Error::Config(format!("CA file {}: {e}", path.display())))?;
                roots.add(cert).map_err(|e| Error::Config(format!("CA file {}: {e}", path.display())))?;
                added += 1;
            }
            if added == 0 {
                return Err(Error::Config(format!("CA file {} holds no certificate", path.display())));
            }
        }
        None => {
            let loaded = rustls_native_certs::load_native_certs();
            for cert in loaded.certs {
                let _ = roots.add(cert);
            }
            if roots.is_empty() {
                return Err(Error::Tls("no system root certificates found; give a CA file".into()));
            }
        }
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| Error::Tls(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}
