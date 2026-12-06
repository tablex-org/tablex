//! Helpers for tests with a scripted server: DSS replies built with the client's own framing.

use std::io::Read;

use crate::ddm::{cp, put};
use crate::dss::{DssType, RequestChain};

pub(crate) fn reply(ty: DssType, corr: u16, payload: &[u8]) -> Vec<u8> {
    let mut c = RequestChain::new();
    c.push(ty, corr, payload);
    c.bytes().to_vec()
}

/// An EXCSATRD that agrees to the manager levels this client asks for.
pub(crate) fn excsatrd() -> Vec<u8> {
    let mut p = Vec::new();
    put(&mut p, cp::EXCSATRD, |b| {
        put(b, cp::MGRLVLLS, |b| {
            for (m, l) in [(cp::AGENT, 10), (cp::SQLAM, 10), (cp::CMNTCPIP, 5), (cp::RDB, 8), (cp::SECMGR, 9), (cp::CCSIDMGR, 1208)] {
                b.extend_from_slice(&u16::to_be_bytes(m));
                b.extend_from_slice(&u16::to_be_bytes(l));
            }
        });
    });
    p
}

/// The payload of the next DSS the client sends.
pub(crate) fn read_request(s: &mut impl Read) -> Vec<u8> {
    let mut h = [0u8; 6];
    s.read_exact(&mut h).unwrap();
    let mut body = vec![0u8; u16::from_be_bytes([h[0], h[1]]) as usize - 6];
    s.read_exact(&mut body).unwrap();
    body
}
