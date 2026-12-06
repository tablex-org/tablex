//! Cancel of a running statement that keeps the session.
//!
//! At access time the server returns an interrupt token (RDBINTTKN in ACCRDBRM). Another connection to
//! the same server asks for the interrupt with INTRDBRQS and that token; the server aborts the request
//! running on the first connection, which then answers it with SQLSTATE 57014 like any failed statement,
//! and the session carries on. The request that cancels uses its own short-lived connection, so nothing
//! of the one being cancelled is touched: no lock, no shared stream.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::conn::Connection;
use crate::ddm::{cp, put, put_bytes, Text};
use crate::dss::{DssType, RequestChain};
use crate::error::{protocol, Result};
use crate::transport::Config;

/// Ends the statement running on the [`Connection`] it came from, from any thread.
#[derive(Clone)]
pub struct Canceller {
    peer: Arc<Config>,
    rdbnam: Arc<str>,
    token: Arc<[u8]>,
    alive: Arc<AtomicBool>,
}

impl Connection {
    /// The handle that cancels this connection's running statement from another thread. `None` when the
    /// server did not return an interrupt token (it cannot interrupt a request then; use
    /// [`Connection::interrupt_flag`], which drops the connection).
    pub fn canceller(&self) -> Option<Canceller> {
        if self.interrupt_token.is_empty() {
            return None;
        }
        Some(Canceller {
            peer: Arc::new(self.peer.clone()),
            rdbnam: self.peer.database.as_str().into(),
            token: self.interrupt_token.as_slice().into(),
            alive: self.alive.clone(),
        })
    }
}

impl Canceller {
    /// Asks the server to abort the statement now running on the connection. The statement fails with
    /// [`Error::Cancelled`] and the connection stays usable; the unit of work stays open (only the
    /// interrupted statement is undone). Does nothing when no statement is running, or when the
    /// connection has ended. Blocks for one round trip on a new connection to the server.
    pub fn cancel(&self) -> Result<()> {
        if !self.alive.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut peer = (*self.peer).clone();
        peer.io_timeout = Some(peer.io_timeout.unwrap_or(Duration::from_secs(10)).min(Duration::from_secs(30)));
        let mut conn = Connection::open(&peer, Text::Utf8)?;
        let result = conn.request_interrupt(&self.rdbnam, &self.token);
        conn.close_socket();
        result
    }
}

impl Connection {
    /// EXCSAT, then INTRDBRQS with the token: the first commands of a connection that never accesses a database.
    fn request_interrupt(&mut self, rdbnam: &str, token: &[u8]) -> Result<()> {
        self.exchange_attributes()?;
        let corr = self.next_correlator();
        let mut chain = RequestChain::new();
        let mut p = Vec::new();
        put(&mut p, cp::INTRDBRQS, |b| {
            put_bytes(b, cp::RDBNAM, &crate::ddm::padded(Text::Utf8, rdbnam, 18));
            put_bytes(b, cp::RDBINTTKN, token);
        });
        chain.push(DssType::Request, corr, &p);
        self.send(&chain)?;
        let reply = self.read_reply()?;
        for obj in reply.objects() {
            let obj = obj?;
            match obj.codepoint {
                cp::CMDCMPRM => return Ok(()),
                c if crate::ddm::is_failure_reply(c) => return Err(self.reply_error(&obj)),
                _ => {}
            }
        }
        Err(protocol("the server did not answer INTRDBRQS"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ddm::{objects, put_u16};
    use crate::error::Error;
    use crate::testkit::{excsatrd, read_request, reply};
    use crate::transport::Config;
    use std::io::Write;
    use std::net::TcpListener;

    /// A server that answers EXCSAT and then INTRDBRQS with `answer`; returns the port and the
    /// INTRDBRQS it saw.
    fn fake_server(answer: Vec<u8>) -> (u16, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let first = read_request(&mut s);
            assert_eq!(objects(&first).next().unwrap().unwrap().codepoint, cp::EXCSAT);
            s.write_all(&reply(DssType::Object, 1, &excsatrd())).unwrap();
            let second = read_request(&mut s);
            s.write_all(&answer).unwrap();
            second
        });
        (port, handle)
    }

    /// A canceller for a connection (to a socket nothing serves) whose interrupts go to `port`.
    fn canceller(port: u16, token: &[u8]) -> Canceller {
        let idle = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = Config::new("127.0.0.1", idle.local_addr().unwrap().port(), "TESTDB", "user", "secret");
        let mut conn = Connection::open(&cfg, Text::Utf8).unwrap();
        conn.interrupt_token = token.to_vec();
        cfg.port = port;
        cfg.io_timeout = Some(Duration::from_secs(5));
        conn.peer = cfg;
        let c = conn.canceller().unwrap();
        // the cancelled connection stays alive for the test
        std::mem::forget(conn);
        c
    }

    #[test]
    fn interrupt_request_carries_the_database_and_the_token() {
        let mut ok = Vec::new();
        put(&mut ok, cp::CMDCMPRM, |b| put_u16(b, cp::SVRCOD, 0));
        let (port, server) = fake_server(reply(DssType::Request, 2, &ok));
        canceller(port, &[0x00, 0xE1]).cancel().unwrap();
        let sent = server.join().unwrap();
        let o = objects(&sent).next().unwrap().unwrap();
        assert_eq!(o.codepoint, cp::INTRDBRQS);
        let kids: Vec<_> = o.children().map(|k| k.unwrap()).collect();
        assert_eq!((kids[0].codepoint, kids[0].data), (cp::RDBNAM, &b"TESTDB            "[..]));
        assert_eq!((kids[1].codepoint, kids[1].data), (cp::RDBINTTKN, &[0x00, 0xE1][..]));
    }

    #[test]
    fn a_refused_token_is_an_error() {
        let mut no = Vec::new();
        put(&mut no, cp::INTTKNRM, |b| put_u16(b, cp::SVRCOD, 8));
        let (port, server) = fake_server(reply(DssType::Request, 2, &no));
        match canceller(port, &[1]).cancel() {
            Err(Error::Reply(r)) => assert_eq!(r.name, "INTTKNRM"),
            other => panic!("{other:?}"),
        }
        server.join().unwrap();
    }

    #[test]
    fn nothing_is_sent_once_the_connection_has_ended() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let cfg = Config::new("127.0.0.1", port, "TESTDB", "user", "secret");
        let mut conn = Connection::open(&cfg, Text::Utf8).unwrap();
        conn.interrupt_token = vec![1];
        let c = conn.canceller().unwrap();
        drop(conn);
        // the open() above is the only connection the listener ever gets
        assert!(listener.accept().is_ok());
        c.cancel().unwrap();
        assert!(listener.accept().is_err());
    }

    #[test]
    fn no_token_no_canceller() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = Config::new("127.0.0.1", listener.local_addr().unwrap().port(), "TESTDB", "user", "secret");
        assert!(Connection::open(&cfg, Text::Utf8).unwrap().canceller().is_none());
    }

    #[test]
    fn sqlstate_57014_is_a_cancel() {
        let ca = |state: &str, code| crate::sqlca::Sqlca { sqlcode: code, sqlstate: state.into(), ..Default::default() };
        assert!(matches!(Error::from_sqlca(ca("57014", -952)), Error::Cancelled(e) if e.sqlcode == -952));
        assert!(matches!(Error::from_sqlca(ca("42704", -204)), Error::Sql(_)));
    }
}
