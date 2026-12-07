//! The connection: handshake (EXCSAT, ACCSEC, SECCHK, ACCRDB), statements, transactions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::ddm::{self, cp, objects, padded, put, put_bytes, put_u16, Object, Text};
use crate::dss::{read_dss, DssType, Dss, RequestChain, MAX_REPLY_BYTES};
use crate::error::{protocol, secchk_reason, AuthError, Error, ReplyError, Result};
use crate::reader::Reader;
use crate::sqlca::{self, Sqlca};
use crate::auth;
use crate::transport::{Config, Security, Transport};

/// The manager levels asked for: the highest this client's data formats were written against.
/// A server that supports less answers with its own levels and the exchange is repeated with those.
const LEVELS: [(u16, u16); 5] = [(cp::AGENT, 10), (cp::SQLAM, 10), (cp::CMNTCPIP, 5), (cp::RDB, 8), (cp::SECMGR, 9)];
/// The lowest SQLAM level whose SQLCARD, SQLDARD and statement layouts this client decodes.
const MIN_SQLAM: u16 = 7;
/// Product id sent in ACCRDB and EXCSAT: a 3-letter product code, then version, release, modification.
/// (Db2 LUW sends its own known clients other descriptor layouts; an unknown product gets the base ones: a
/// BOOLEAN column is then described as SMALLINT, not with the DRDA boolean type, whatever SQLAM level is asked.)
const PRODUCT_ID: &str = "TBX01000";
/// User id and password in the clear (SECMEC 3).
const SECMEC_USRIDPWD: u16 = 3;
/// Encrypted user id and password (SECMEC 9). ACCSEC names the algorithm (ENCALG) and no key length: a
/// server refuses the request when it carries an explicit ENCKEYLEN, and the algorithm's own is used.
const SECMEC_EUSRIDPWD: u16 = 9;
/// SECCHKCD of an ACCSECRD that says the server does not support the ENCALG asked for.
const SECCHKCD_ENCALG: u8 = 0x1B;

/// `Security::Auto` inside TLS: the clear first, encrypted for a server that wants that.
const IN_TLS: &[Mechanism] = &[Mechanism::Plain, ENCRYPTED[0], ENCRYPTED[1]];

/// The mechanisms to try, in order. A server that refuses one says what it offers instead; the next attempt
/// needs a new connection (ACCSEC is valid once). `Auto` outside TLS never falls back to the clear: a user who
/// wants that on a plain socket says so with `Security::Plain`.
fn mechanisms(config: &Config) -> &'static [Mechanism] {
    match (config.security, config.tls.is_some()) {
        (Security::Plain, _) => &[Mechanism::Plain],
        (Security::Encrypted, _) | (Security::Auto, false) => ENCRYPTED,
        (Security::Auto, true) => IN_TLS,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mechanism {
    Plain,
    Encrypted(auth::Cipher),
}

/// Encrypted login, strongest first: a server that knows no AES (SECCHKCD x1B for its ENCALG) gets DES.
const ENCRYPTED: &[Mechanism] = &[Mechanism::Encrypted(auth::Cipher::Aes), Mechanism::Encrypted(auth::Cipher::Des)];

/// How a handshake ended: the server granted access, or named the mechanisms it offers instead.
enum Access {
    Granted,
    Refused(Vec<u16>),
}

/// How the user id and password were sent when the connection was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authentication {
    /// In the clear (the connection should then be TLS).
    Plain,
    /// Encrypted with AES-256 under a Diffie-Hellman key.
    Aes256,
    /// Encrypted with DES under a Diffie-Hellman key (servers without AES).
    Des,
}

/// What the server told about itself in EXCSATRD and ACCRDBRM.
#[derive(Debug, Clone, Default)]
pub struct ServerInfo {
    /// Product id from ACCRDBRM, e.g. `SQL12012` (product `SQL`, version 12, release 01, modification 2).
    pub product_id: String,
    /// SRVCLSNM, e.g. `QDB2/LINUXX8664`.
    pub class_name: String,
    /// SRVNAM.
    pub server_name: String,
    /// SRVRLSLV, e.g. `SQL12012`.
    pub release_level: String,
    /// The manager levels the server agreed to: (manager code point, level).
    pub managers: Vec<(u16, u16)>,
    /// TYPDEFNAM: `QTDSQLX86` for Linux/Windows servers (little-endian numbers).
    pub typedef: String,
    /// CCSIDs of single-byte, double-byte and mixed data as the server sends them (1208, 1200, 1208).
    pub ccsid_sbc: u16,
    pub ccsid_dbc: u16,
    pub ccsid_mbc: u16,
}

impl ServerInfo {
    pub fn manager_level(&self, manager: u16) -> Option<u16> {
        self.managers.iter().find(|(m, _)| *m == manager).map(|(_, l)| *l)
    }
}

/// The package a dynamic statement runs under. Db2 LUW binds the CLI packages into every database, so a
/// client that does not bind its own uses one of them: `NULLID.SYSSH200` is the cursor-with-hold,
/// cursor-stability one, with consistency token `SYSLVL01`.
#[derive(Debug, Clone)]
pub(crate) struct Package {
    pub collection: String,
    pub name: String,
    pub token: [u8; 8],
}

impl Default for Package {
    fn default() -> Self {
        Package { collection: "NULLID".into(), name: "SYSSH200".into(), token: *b"SYSLVL01" }
    }
}

pub struct Connection {
    pub(crate) transport: Transport,
    /// Encoding of the DDM text this client sends.
    pub(crate) text: Text,
    /// Encoding of the DDM text the server sends (its CCSID manager answer; 850 and 819 read as ASCII).
    recv: Text,
    pub(crate) le: bool,
    correlator: u16,
    server: ServerInfo,
    rdbnam: Vec<u8>,
    package: Package,
    broken: bool,
    /// RDBINTTKN of ACCRDBRM: what another connection needs to interrupt this one (empty: not offered).
    pub(crate) interrupt_token: Vec<u8>,
    /// Settings to reach the server again for an interrupt (without the password).
    pub(crate) peer: Config,
    /// How the user id and password were sent.
    authentication: Authentication,
    /// Cleared when this connection ends, so a late cancel does not hit whatever reuses the token.
    pub(crate) alive: Arc<AtomicBool>,
}

/// All the DSSs of one reply chain.
pub(crate) struct Reply {
    pub dss: Vec<Dss>,
}

impl Reply {
    pub(crate) fn objects(&self) -> impl Iterator<Item = Result<Object<'_>>> {
        self.dss.iter().flat_map(|d| objects(&d.payload))
    }
}

impl Connection {
    /// Connects, negotiates the protocol levels and authenticates.
    pub fn connect(config: &Config) -> Result<Connection> {
        Self::connect_with(config, Text::Utf8)
    }

    pub(crate) fn connect_with(config: &Config, text: Text) -> Result<Connection> {
        Self::connect_with_order(config, text, mechanisms(config))
    }

    fn connect_with_order(config: &Config, text: Text, order: &[Mechanism]) -> Result<Connection> {
        let mut offered = Vec::new();
        for &mechanism in order {
            let mut conn = Self::open(config, text)?;
            // A server that accepts the socket and never answers must not hold the login for ever: it waits
            // no longer than the connect timeout, then the configured limit applies.
            conn.transport.set_io_timeout(Some(config.connect_timeout))?;
            match conn.handshake(config, mechanism) {
                Ok(Access::Granted) => {
                    conn.transport.set_io_timeout(config.io_timeout)?;
                    conn.authentication = match mechanism {
                        Mechanism::Plain => Authentication::Plain,
                        Mechanism::Encrypted(auth::Cipher::Aes) => Authentication::Aes256,
                        Mechanism::Encrypted(auth::Cipher::Des) => Authentication::Des,
                    };
                    return Ok(conn);
                }
                Ok(Access::Refused(list)) => {
                    conn.close_socket();
                    offered = list;
                }
                Err(e) => {
                    conn.close_socket();
                    return Err(e);
                }
            }
        }
        Err(match config.security {
            Security::Auto => Error::UnsupportedSecurity(offered),
            wanted => Error::SecurityMismatch { wanted, offered },
        })
    }

    /// A connection on a fresh socket, before any exchange.
    pub(crate) fn open(config: &Config, text: Text) -> Result<Connection> {
        let transport = Transport::connect(config)?;
        Ok(Connection {
            transport,
            text,
            recv: text,
            le: true,
            correlator: 0,
            server: ServerInfo::default(),
            rdbnam: padded(text, &config.database, 18),
            package: Package::default(),
            broken: false,
            interrupt_token: Vec::new(),
            authentication: Authentication::Plain,
            peer: Config { password: String::new(), ..config.clone() },
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

    /// Closes the socket and marks the connection as ended.
    pub(crate) fn close_socket(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.transport.shutdown();
    }

    /// How this connection's user id and password were sent to the server.
    pub fn authentication(&self) -> Authentication {
        self.authentication
    }

    pub fn server_info(&self) -> &ServerInfo {
        &self.server
    }

    /// The flag another thread sets to end a wait for the server with `Error::Interrupted`.
    /// An interrupted call leaves the connection unusable: prefer [`Connection::canceller`].
    pub fn interrupt_flag(&self) -> Arc<AtomicBool> {
        self.transport.interrupt_flag()
    }

    fn ccsid(&self) -> u16 {
        if self.text == Text::Utf8 {
            1208
        } else {
            500
        }
    }

    /// EXCSAT: names, manager levels, and the CCSID of the DDM character parameters.
    pub(crate) fn exchange_attributes(&mut self) -> Result<()> {
        let mut levels = LEVELS.to_vec();
        let mut attempt = 0;
        let managers = loop {
            let mut chain = RequestChain::new();
            let corr = self.next_correlator();
            chain.push(DssType::Request, corr, &self.excsat(&levels));
            self.send(&chain)?;
            let reply = self.read_reply()?;
            let mut managers = Vec::new();
            let mut conflict = false;
            for obj in reply.objects() {
                let obj = obj?;
                match obj.codepoint {
                    cp::EXCSATRD => self.read_excsatrd(&obj, &mut managers)?,
                    0x1210 => conflict = true, // MGRLVLRM: the levels asked for are above what the server has
                    c if ddm::is_failure_reply(c) => return Err(self.reply_error(&obj)),
                    _ => {}
                }
            }
            if !conflict {
                break managers;
            }
            attempt += 1;
            if attempt > 1 {
                return Err(protocol("the server keeps refusing the manager levels offered"));
            }
            // Ask for what the server says it has, where that is lower.
            for (m, l) in levels.iter_mut() {
                if let Some((_, theirs)) = managers.iter().find(|(sm, _)| sm == m) {
                    if *theirs != 0 && *theirs < *l {
                        *l = *theirs;
                    }
                }
            }
        };
        let ccsid = managers.iter().find(|(m, _)| *m == cp::CCSIDMGR).map(|(_, l)| *l).unwrap_or(0);
        if ccsid == 0 || ccsid == 0xFFFF {
            return Err(Error::Protocol(format!("the server does not support CCSID {} for DDM text", self.ccsid())));
        }
        let sqlam = managers.iter().find(|(m, _)| *m == cp::SQLAM).map(|(_, l)| *l).unwrap_or(0);
        if sqlam < MIN_SQLAM {
            return Err(Error::Protocol(format!("the server's SQL application manager level {sqlam} is below the {MIN_SQLAM} this client needs")));
        }
        self.server.managers = managers;
        Ok(())
    }

    fn handshake(&mut self, config: &Config, mechanism: Mechanism) -> Result<Access> {
        self.exchange_attributes()?;
        match mechanism {
            // ACCSEC, SECCHK and ACCRDB in one flight
            Mechanism::Plain => {
                let mut chain = RequestChain::new();
                let corr = self.next_correlator();
                let mut p = Vec::new();
                put(&mut p, cp::ACCSEC, |b| {
                    put_u16(b, cp::SECMEC, SECMEC_USRIDPWD);
                    put_bytes(b, cp::RDBNAM, &self.rdbnam);
                });
                chain.push(DssType::Request, corr, &p);
                let corr = self.next_correlator();
                let mut p = Vec::new();
                put(&mut p, cp::SECCHK, |b| {
                    put_u16(b, cp::SECMEC, SECMEC_USRIDPWD);
                    put_bytes(b, cp::RDBNAM, &self.rdbnam);
                    put_bytes(b, cp::PASSWORD, &self.text.encode(&config.password));
                    put_bytes(b, cp::USRID, &self.text.encode(&config.user));
                });
                chain.push(DssType::Request, corr, &p);
                self.push_accrdb(&mut chain);
                self.send(&chain)?;
                let reply = self.read_reply()?;
                self.finish_access(&reply, SECMEC_USRIDPWD)
            }
            // ACCSEC first: the SECCHK needs the server's key from its answer
            Mechanism::Encrypted(cipher) => {
                let exchange = auth::Exchange::new(cipher)?;
                let mut chain = RequestChain::new();
                let corr = self.next_correlator();
                let mut p = Vec::new();
                put(&mut p, cp::ACCSEC, |b| {
                    put_u16(b, cp::SECMEC, SECMEC_EUSRIDPWD);
                    put_bytes(b, cp::RDBNAM, &self.rdbnam);
                    put_bytes(b, cp::SECTKN, &exchange.public);
                    put_u16(b, cp::ENCALG, cipher.encalg());
                });
                chain.push(DssType::Request, corr, &p);
                self.send(&chain)?;
                let reply = self.read_reply()?;
                let mut server_key = Vec::new();
                for obj in reply.objects() {
                    let obj = obj?;
                    if obj.codepoint == cp::ACCSECRD {
                        let mechs = secmecs(&obj)?;
                        // not offered, or offered with other encryption (SECCHKCD x1B)
                        if !mechs.contains(&SECMEC_EUSRIDPWD) || obj.children().flatten().any(|c| c.codepoint == cp::SECCHKCD && c.data == [SECCHKCD_ENCALG]) {
                            return Ok(Access::Refused(mechs));
                        }
                        for child in obj.children() {
                            let child = child?;
                            if child.codepoint == cp::SECTKN {
                                server_key = child.data.to_vec();
                            }
                        }
                    }
                }
                self.check(&reply)?;
                // the user id and password are encrypted as EBCDIC text, whatever the DDM text is
                let user = auth::ebcdic(&config.user, "user id")?;
                let password = auth::ebcdic(&config.password, "password")?;
                let key = exchange.credentials_key(&server_key)?;
                let mut chain = RequestChain::new();
                let corr = self.next_correlator();
                let mut p = Vec::new();
                put(&mut p, cp::SECCHK, |b| {
                    put_u16(b, cp::SECMEC, SECMEC_EUSRIDPWD);
                    put_bytes(b, cp::RDBNAM, &self.rdbnam);
                    put_bytes(b, cp::SECTKN, &key.encrypt(&user));
                    put_bytes(b, cp::SECTKN, &key.encrypt(&password));
                });
                chain.push(DssType::Request, corr, &p);
                self.push_accrdb(&mut chain);
                self.send(&chain)?;
                let reply = self.read_reply()?;
                self.finish_access(&reply, SECMEC_EUSRIDPWD)
            }
        }
    }

    fn push_accrdb(&mut self, chain: &mut RequestChain) {
        let corr = self.next_correlator();
        let crrtkn = self.correlation_token();
        let mut p = Vec::new();
        put(&mut p, cp::ACCRDB, |b| {
            put_bytes(b, cp::RDBNAM, &self.rdbnam);
            put_u16(b, cp::RDBACCCL, cp::SQLAM);
            put_bytes(b, cp::PRDID, &self.text.encode(PRODUCT_ID));
            put_bytes(b, cp::TYPDEFNAM, &self.text.encode("QTDSQLX86"));
            put(b, cp::TYPDEFOVR, |b| {
                put_u16(b, cp::CCSIDSBC, 1208);
                put_u16(b, cp::CCSIDMBC, 1208);
                put_u16(b, cp::CCSIDDBC, 1200);
            });
            put_bytes(b, cp::CRRTKN, crrtkn.as_bytes());
        });
        chain.push(DssType::Request, corr, &p);
    }

    /// Reads the answer to the flight that ends in ACCRDB (SECCHKRM, ACCRDBRM).
    fn finish_access(&mut self, reply: &Reply, mechanism: u16) -> Result<Access> {
        let mut accrdb_ok = false;
        for obj in reply.objects() {
            let obj = obj?;
            match obj.codepoint {
                cp::ACCSECRD => {
                    let mechs = secmecs(&obj)?;
                    if !mechs.contains(&mechanism) {
                        return Ok(Access::Refused(mechs));
                    }
                }
                cp::SECCHKRM => {
                    let code = secchkcd(&obj)?;
                    if code != 0 {
                        return Err(Error::Auth(AuthError { code, reason: secchk_reason(code) }));
                    }
                }
                cp::ACCRDBRM => {
                    self.read_accrdbrm(&obj)?;
                    accrdb_ok = true;
                }
                _ => {}
            }
        }
        // RDBNFNRM (unknown database), RDBAFLRM with its SQLCARD, SYNTAXRM and the other failures
        self.check(reply)?;
        if !accrdb_ok {
            return Err(protocol("the server did not answer ACCRDB"));
        }
        Ok(Access::Granted)
    }

    fn excsat(&self, levels: &[(u16, u16)]) -> Vec<u8> {
        let mut p = Vec::new();
        put(&mut p, cp::EXCSAT, |b| {
            put_bytes(b, cp::EXTNAM, &self.text.encode("tablex-drda"));
            put_bytes(b, cp::SRVNAM, &self.text.encode("tablex"));
            put_bytes(b, cp::SRVRLSLV, &self.text.encode(PRODUCT_ID));
            put_bytes(b, cp::SRVCLSNM, &self.text.encode("TABLEX"));
            put(b, cp::MGRLVLLS, |b| {
                for &(m, l) in levels.iter().chain([(cp::CCSIDMGR, self.ccsid())].iter()) {
                    b.extend_from_slice(&m.to_be_bytes());
                    b.extend_from_slice(&l.to_be_bytes());
                }
            });
        });
        p
    }

    fn read_excsatrd(&mut self, obj: &Object<'_>, managers: &mut Vec<(u16, u16)>) -> Result<()> {
        let children: Vec<Object<'_>> = obj.children().collect::<Result<_>>()?;
        // the manager levels first: the CCSID manager's level says how the names are encoded
        for child in children.iter().filter(|c| c.codepoint == cp::MGRLVLLS) {
            for pair in child.data.chunks(4).filter(|p| p.len() == 4) {
                managers.push((u16::from_be_bytes([pair[0], pair[1]]), u16::from_be_bytes([pair[2], pair[3]])));
            }
        }
        if let Some((_, ccsid)) = managers.iter().find(|(m, _)| *m == cp::CCSIDMGR) {
            self.recv = if *ccsid == 500 { Text::Ebcdic500 } else { Text::Utf8 };
        }
        for child in children {
            match child.codepoint {
                cp::SRVCLSNM => self.server.class_name = self.recv.decode(child.data),
                cp::SRVNAM => self.server.server_name = self.recv.decode(child.data),
                cp::SRVRLSLV => self.server.release_level = self.recv.decode(child.data),
                _ => {}
            }
        }
        Ok(())
    }

    fn read_accrdbrm(&mut self, obj: &Object<'_>) -> Result<()> {
        for child in obj.children() {
            let child = child?;
            match child.codepoint {
                cp::PRDID => self.server.product_id = self.recv.decode(child.data),
                cp::RDBINTTKN => self.interrupt_token = child.data.to_vec(),
                cp::TYPDEFNAM => {
                    let name = self.recv.decode(child.data);
                    self.le = match name.trim_end() {
                        "QTDSQLX86" => true,
                        "QTDSQLASC" => false,
                        other => return Err(Error::Protocol(format!("the server answers with the data type definition {other}, which this client does not read"))),
                    };
                    self.server.typedef = name.trim_end().to_owned();
                }
                cp::TYPDEFOVR => {
                    for ccsid in child.children() {
                        let ccsid = ccsid?;
                        match ccsid.codepoint {
                            cp::CCSIDSBC => self.server.ccsid_sbc = ccsid.u16()?,
                            cp::CCSIDDBC => self.server.ccsid_dbc = ccsid.u16()?,
                            cp::CCSIDMBC => self.server.ccsid_mbc = ccsid.u16()?,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if self.server.ccsid_sbc != 1208 || self.server.ccsid_mbc != 1208 {
            return Err(Error::Protocol(format!(
                "the server sends character data in CCSID {}/{}, not UTF-8 (1208)",
                self.server.ccsid_sbc, self.server.ccsid_mbc
            )));
        }
        Ok(())
    }

    fn correlation_token(&self) -> String {
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        format!("tablex.{}.{secs}", std::process::id())
    }

    pub(crate) fn next_correlator(&mut self) -> u16 {
        self.correlator = if self.correlator >= 0x7FFF { 1 } else { self.correlator + 1 };
        self.correlator
    }

    pub(crate) fn send(&mut self, chain: &RequestChain) -> Result<()> {
        if self.broken {
            return Err(Error::Broken("an earlier call failed in the middle of an exchange"));
        }
        #[cfg(test)]
        crate::trace::trace_send(chain.bytes());
        match self.transport.write_all(chain.bytes()) {
            Ok(()) => Ok(()),
            Err(e) => Err(self.fail(e)),
        }
    }

    /// Reads DSSs up to the end of the chain.
    pub(crate) fn read_reply(&mut self) -> Result<Reply> {
        let mut dss = Vec::new();
        let mut budget = MAX_REPLY_BYTES;
        loop {
            match read_dss(&mut self.transport, &mut budget) {
                Ok(d) => {
                    #[cfg(test)]
                    crate::trace::trace_recv(&d);
                    let chained = d.chained;
                    dss.push(d);
                    if !chained {
                        return Ok(Reply { dss });
                    }
                }
                Err(e) => return Err(self.fail(e)),
            }
        }
    }

    /// An error in the middle of an exchange leaves unread bytes behind: the connection cannot be used.
    pub(crate) fn fail(&mut self, e: Error) -> Error {
        if matches!(e, Error::Io(_) | Error::Closed | Error::Timeout | Error::Interrupted | Error::Protocol(_) | Error::Tls(_)) {
            self.broken = true;
            self.close_socket();
        }
        e
    }

    pub(crate) fn reply_error(&self, obj: &Object<'_>) -> Error {
        let mut err = ReplyError {
            codepoint: obj.codepoint,
            name: ddm::reply_name(obj.codepoint).map(str::to_owned).unwrap_or_else(|| format!("RM x{:04X}", obj.codepoint)),
            severity: None,
            detail: None,
            about: None,
        };
        for child in obj.children().flatten() {
            match child.codepoint {
                cp::SVRCOD => err.severity = child.u16().ok(),
                cp::SYNERRCD => err.detail = child.u16().ok().map(|v| ("SYNERRCD", v)),
                cp::PRCCNVCD => err.detail = child.u16().ok().map(|v| ("PRCCNVCD", v)),
                cp::CODPNTDR => err.about = child.u16().ok(),
                _ => {}
            }
        }
        Error::Reply(err)
    }

    /// The PKGNAMCSN parameter: the package, its consistency token and the section number.
    pub(crate) fn pkgnamcsn(&self, section: u16) -> Vec<u8> {
        let mut v = Vec::with_capacity(64);
        v.extend_from_slice(&self.rdbnam);
        v.extend_from_slice(&padded(self.text, &self.package.collection, 18));
        v.extend_from_slice(&padded(self.text, &self.package.name, 18));
        v.extend_from_slice(&self.package.token);
        v.extend_from_slice(&section.to_be_bytes());
        v
    }

    /// Runs a statement that returns no rows (DDL, INSERT, UPDATE, DELETE, SET, CALL without results)
    /// and returns the number of rows it affected. The unit of work stays open: call `commit`.
    pub fn execute(&mut self, sql: &str) -> Result<u64> {
        self.ready()?;
        let corr = self.next_correlator();
        let mut chain = RequestChain::new();
        let mut p = Vec::new();
        put(&mut p, cp::EXCSQLIMM, |b| put_bytes(b, cp::PKGNAMCSN, &self.pkgnamcsn(SECTION)));
        chain.push(DssType::Request, corr, &p);
        chain.push(DssType::Object, corr, &self.sqlstt(sql));
        self.send(&chain)?;
        let reply = self.read_reply()?;
        let ca = self.check(&reply)?;
        Ok(ca.map(|c| c.sqlerrd[2].max(0) as u64).unwrap_or(0))
    }

    /// Commits the unit of work.
    pub fn commit(&mut self) -> Result<()> {
        self.end_unit_of_work(cp::RDBCMM)
    }

    /// Rolls the unit of work back.
    pub fn rollback(&mut self) -> Result<()> {
        self.end_unit_of_work(cp::RDBRLLBCK)
    }

    fn end_unit_of_work(&mut self, command: u16) -> Result<()> {
        self.ready()?;
        let corr = self.next_correlator();
        let mut chain = RequestChain::new();
        let mut p = Vec::new();
        put(&mut p, command, |_| {});
        chain.push(DssType::Request, corr, &p);
        self.send(&chain)?;
        let reply = self.read_reply()?;
        self.check(&reply).map(|_| ())
    }

    /// Ends the session by closing the socket (DRDA has no disconnect command). The server rolls back an
    /// open unit of work: commit first to keep it.
    pub fn close(mut self) -> Result<()> {
        self.close_socket();
        self.broken = true;
        Ok(())
    }

    /// Refuses a call on a connection that is unusable or has a cursor open.
    pub(crate) fn ready(&self) -> Result<()> {
        if self.broken {
            return Err(Error::Broken("an earlier call failed in the middle of an exchange"));
        }
        Ok(())
    }

    /// SQLSTT: an SQL statement as the DDM object: group indicator, 4-byte length, the text, and the
    /// null indicator of the (unused) single-byte variant.
    pub(crate) fn sqlstt(&self, sql: &str) -> Vec<u8> {
        let mut p = Vec::with_capacity(sql.len() + 16);
        put(&mut p, cp::SQLSTT, |b| {
            // the statement is data: UTF-8, the CCSID given in ACCRDB, whatever the DDM text encoding is
            b.push(0);
            b.extend_from_slice(&(sql.len() as u32).to_be_bytes());
            b.extend_from_slice(sql.as_bytes());
            b.push(0xFF);
        });
        p
    }

    /// Looks at a command's reply for failures. An SQL error (SQLCARD with a negative SQLCODE, or
    /// SQLERRRM and the like) becomes `Error::Sql`, any other failure reply message `Error::Reply`.
    /// Returns the SQLCA of the reply (the last one), `None` for the null SQLCA.
    pub(crate) fn check(&mut self, reply: &Reply) -> Result<Option<Sqlca>> {
        let mut failure: Option<Error> = None;
        let mut card: Option<Sqlca> = None;
        for obj in reply.objects() {
            let obj = obj.map_err(|e| self.fail(e))?;
            match obj.codepoint {
                cp::SQLCARD => {
                    let mut r = Reader::new(obj.data, self.le);
                    let ca = sqlca::read(&mut r).map_err(|_| protocol("SQLCARD cut short"))?;
                    // the first error is the cause; later ones (the implicit prepare of a chained OPNQRY) follow from it
                    if let Some(ca) = ca {
                        if card.as_ref().is_none_or(|c| !c.is_error()) {
                            card = Some(ca);
                        }
                    }
                }
                cp::RDBNFNRM => failure = failure.or(Some(Error::DatabaseNotFound(self.text.decode(&self.rdbnam).trim_end().to_owned()))),
                c if ddm::is_failure_reply(c) => failure = failure.or(Some(self.reply_error(&obj))),
                _ => {}
            }
        }
        match card {
            Some(ca) if ca.is_error() => Err(Error::from_sqlca(ca)),
            card => match failure {
                Some(e) => Err(e),
                None => Ok(card),
            },
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
    }
}

/// The section of the package every statement runs in: one statement is open at a time.
pub(crate) const SECTION: u16 = 1;

fn secmecs(obj: &Object<'_>) -> Result<Vec<u16>> {
    for child in obj.children() {
        let child = child?;
        if child.codepoint == cp::SECMEC {
            return Ok(child.data.chunks(2).filter(|c| c.len() == 2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect());
        }
    }
    Ok(Vec::new())
}

fn secchkcd(obj: &Object<'_>) -> Result<u8> {
    for child in obj.children() {
        let child = child?;
        if child.codepoint == cp::SECCHKCD {
            return child.data.first().copied().ok_or_else(|| protocol("SECCHKCD is empty"));
        }
    }
    Err(protocol("SECCHKRM without SECCHKCD"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_config() -> Config {
        let uri = std::env::var("TABLEX_TEST_DB2_URI").expect("set TABLEX_TEST_DB2_URI");
        let u = url::Url::parse(&uri).unwrap();
        let dec = |s: &str| percent_encoding::percent_decode_str(s).decode_utf8().unwrap().into_owned();
        let mut cfg = Config::new(u.host_str().unwrap(), u.port().unwrap(), u.path().trim_start_matches('/'), dec(u.username()), dec(u.password().unwrap_or("")));
        // Auto sends no clear password outside TLS: a server that does not encrypt logins is asked for Plain
        if !matches!(std::env::var("TABLEX_TEST_DB2_AUTH").as_deref(), Ok("encrypt_aes") | Ok("encrypt_des")) {
            cfg.security = Security::Plain;
        }
        cfg
    }

    /// The fallback for servers that keep the DDM text in EBCDIC 500: the server accepts it here too.
    #[test]
    #[ignore]
    fn ebcdic_ddm_text_works_against_the_live_server() {
        let mut c = Connection::connect_with(&live_config(), Text::Ebcdic500).unwrap();
        assert_eq!(c.execute("create table db2inst1.tbx_drda_ebcdic (a varchar(20))").unwrap_or(0), 0);
        c.execute("insert into db2inst1.tbx_drda_ebcdic values ('Tiếng Việt')").unwrap();
        let mut cur = c.query("select a from db2inst1.tbx_drda_ebcdic").unwrap();
        let mut got = Vec::new();
        cur.for_each(|r| got.push(r[0].to_string())).unwrap();
        drop(cur);
        assert_eq!(got, ["Tiếng Việt"]);
        match c.query("select * from db2inst1.no_such_table_zz") {
            Err(Error::Sql(e)) => assert_eq!(e.sqlcode, -204),
            other => panic!("{:?}", other.map(|_| ())),
        }
        c.execute("drop table db2inst1.tbx_drda_ebcdic").unwrap();
        c.commit().unwrap();
        assert_eq!(c.server_info().ccsid_sbc, 1208);
    }

    /// DES is for servers without AES; the test server has both, so the DES path is asked for directly. Runs
    /// when the server encrypts logins (`TABLEX_TEST_DB2_AUTH=encrypt_aes` or `encrypt_des`).
    #[test]
    #[ignore]
    fn des_login_works_against_the_live_server() {
        if !matches!(std::env::var("TABLEX_TEST_DB2_AUTH").as_deref(), Ok("encrypt_aes") | Ok("encrypt_des")) {
            return;
        }
        let mut c = Connection::connect_with_order(&live_config(), Text::Utf8, &[Mechanism::Encrypted(auth::Cipher::Des)]).unwrap();
        assert_eq!(c.authentication(), Authentication::Des);
        let mut cur = c.query("values 1").unwrap();
        let mut n = 0;
        cur.for_each(|_| n += 1).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn auto_outside_tls_never_falls_back_to_the_clear() {
        let mut cfg = Config::new("h", 1, "DB", "u", "p");
        cfg.security = Security::Auto;
        assert_eq!(mechanisms(&cfg), ENCRYPTED);
        cfg.security = Security::Plain;
        assert_eq!(mechanisms(&cfg), [Mechanism::Plain]);
        cfg.tls = Some(crate::TlsConfig::default());
        cfg.security = Security::Auto;
        assert_eq!(mechanisms(&cfg), IN_TLS);
        cfg.tls = None;
        cfg.security = Security::Encrypted;
        assert_eq!(mechanisms(&cfg), ENCRYPTED);
    }

    #[test]
    fn a_server_that_never_answers_the_login_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            // hold the socket open and silent until the client gives up
            let mut rest = Vec::new();
            let _ = std::io::Read::read_to_end(&mut s, &mut rest);
        });
        let mut cfg = Config::new("127.0.0.1", port, "TESTDB", "user", "secret");
        cfg.connect_timeout = std::time::Duration::from_millis(500);
        cfg.io_timeout = None;
        let started = std::time::Instant::now();
        assert!(matches!(Connection::connect(&cfg), Err(Error::Timeout)));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        server.join().unwrap();
    }

    /// ACCSECRD as a server with AES_ONLY answers a DES request: its mechanisms, SECCHKCD x1B, its ENCALG.
    fn accsecrd_refusing_the_algorithm() -> Vec<u8> {
        let mut p = Vec::new();
        put(&mut p, cp::ACCSECRD, |b| {
            put_bytes(b, cp::SECMEC, &[0, 7, 0, 9, 0, 10]);
            put_bytes(b, cp::SECCHKCD, &[SECCHKCD_ENCALG]);
            put_u16(b, cp::ENCALG, 2);
        });
        p
    }

    #[test]
    fn a_server_that_refuses_the_algorithm_is_not_given_the_credentials() {
        use crate::testkit::{excsatrd, read_request, reply};
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            read_request(&mut s);
            s.write_all(&reply(DssType::Object, 1, &excsatrd())).unwrap();
            let accsec = read_request(&mut s);
            assert_eq!(objects(&accsec).next().unwrap().unwrap().codepoint, cp::ACCSEC);
            s.write_all(&reply(DssType::Object, 2, &accsecrd_refusing_the_algorithm())).unwrap();
            // nothing else arrives: the client closes the connection
            let mut rest = Vec::new();
            std::io::Read::read_to_end(&mut s, &mut rest).unwrap();
            assert!(rest.is_empty(), "the client sent {} more bytes", rest.len());
        });
        let mut cfg = Config::new("127.0.0.1", port, "TESTDB", "user", "secret");
        cfg.io_timeout = Some(std::time::Duration::from_secs(5));
        cfg.security = Security::Encrypted;
        let order = [Mechanism::Encrypted(auth::Cipher::Aes)];
        match Connection::connect_with_order(&cfg, Text::Utf8, &order) {
            Err(Error::SecurityMismatch { wanted: Security::Encrypted, offered }) => assert_eq!(offered, [7, 9, 10]),
            other => panic!("{:?}", other.map(|_| ())),
        }
        server.join().unwrap();
    }
}
