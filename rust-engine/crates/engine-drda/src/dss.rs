//! Data stream structures (DSS): the 6-byte envelope every DDM object travels in.
//!
//! ```text
//! +--------+------+--------+-----------+
//! | length | 0xD0 | format | correlator|   length: 2 bytes, bit 15 = "continued in the next segment"
//! +--------+------+--------+-----------+   format: bit 6 chained, bit 5 continue-on-error,
//!                                                   bit 4 next DSS has the same correlator, bits 0-3 type
//! ```
//! A DSS longer than 32767 bytes is cut into segments: the first keeps the 6-byte header, each following
//! segment is only a 2-byte length (again with bit 15 set while more follow) and its data.

use crate::error::{protocol, Result};
use crate::transport::ByteSource;

pub(crate) const DDM_MAGIC: u8 = 0xD0;
const CHAINED: u8 = 0x40;
const SAME_CORRELATOR: u8 = 0x10;
const CONTINUED: u16 = 0x8000;
/// The largest DSS segment, header included.
const MAX_SEGMENT: usize = 32767;
/// What one reply (all the DSSs of a chain) may hold, segment headers included: a few query blocks of rows
/// and descriptors plus a LOB of the 1 GiB the client reads from one column. A server that streams on is
/// ended with a protocol error, not followed into an out-of-memory.
pub(crate) const MAX_REPLY_BYTES: usize = (1 << 30) + 4 * crate::query::QUERY_BLOCK_SIZE as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DssType {
    Request = 1,
    Object = 3,
}

/// Builds a chain of request/object DSSs. Chaining flags are patched into the previous DSS when the next
/// one is pushed, so the chain is complete the moment the last `push` returns.
#[derive(Default)]
pub(crate) struct RequestChain {
    buf: Vec<u8>,
    /// Offset of the first header of the last DSS, and its correlator.
    last: Option<(usize, u16)>,
}

impl RequestChain {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Adds one DSS carrying `payload` (already DDM-encoded objects).
    pub(crate) fn push(&mut self, ty: DssType, correlator: u16, payload: &[u8]) {
        if let Some((at, prev)) = self.last {
            self.buf[at + 3] |= CHAINED | if prev == correlator { SAME_CORRELATOR } else { 0 };
        }
        let start = self.buf.len();
        let first = payload.len().min(MAX_SEGMENT - 6);
        let more = first < payload.len();
        let len = (first + 6) as u16 | if more { CONTINUED } else { 0 };
        self.buf.extend_from_slice(&len.to_be_bytes());
        self.buf.push(DDM_MAGIC);
        self.buf.push(ty as u8);
        self.buf.extend_from_slice(&correlator.to_be_bytes());
        self.buf.extend_from_slice(&payload[..first]);
        let mut rest = &payload[first..];
        while !rest.is_empty() {
            let take = rest.len().min(MAX_SEGMENT - 2);
            let more = take < rest.len();
            let len = (take + 2) as u16 | if more { CONTINUED } else { 0 };
            self.buf.extend_from_slice(&len.to_be_bytes());
            self.buf.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
        }
        self.last = Some((start, correlator));
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.buf
    }
}

/// One received DSS with its segments joined (`ty`, `same_correlator` and `correlator` are for traces and tests).
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct Dss {
    pub ty: u8,
    pub chained: bool,
    pub same_correlator: bool,
    pub correlator: u16,
    pub payload: Vec<u8>,
}

/// Reads one DSS. `budget` is what is left of the reply's `MAX_REPLY_BYTES`: every segment is taken from it.
pub(crate) fn read_dss(transport: &mut impl ByteSource, budget: &mut usize) -> Result<Dss> {
    let header = transport.read_array::<6>()?;
    let mut len = u16::from_be_bytes([header[0], header[1]]);
    if header[2] != DDM_MAGIC {
        return Err(protocol(format!("DSS header without the 0xD0 identifier: {:02X?}", header)));
    }
    let format = header[3];
    let mut payload = Vec::new();
    let mut first = true;
    loop {
        let size = (len & !CONTINUED) as usize;
        let head = if first { 6 } else { 2 };
        if size < head {
            return Err(protocol(format!("DSS segment length {size} is shorter than its header")));
        }
        if size > *budget {
            return Err(protocol(format!("the reply is longer than the {MAX_REPLY_BYTES} bytes this client accepts")));
        }
        *budget -= size;
        transport.read_into(size - head, &mut payload)?;
        if len & CONTINUED == 0 {
            break;
        }
        len = u16::from_be_bytes(transport.read_array::<2>()?);
        first = false;
    }
    Ok(Dss {
        ty: format & 0x0F,
        chained: format & CHAINED != 0,
        same_correlator: format & SAME_CORRELATOR != 0,
        correlator: u16::from_be_bytes([header[4], header[5]]),
        payload,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_flags_and_correlators() {
        let mut c = RequestChain::new();
        c.push(DssType::Request, 1, &[0, 4, 0x10, 0x41]);
        c.push(DssType::Request, 2, &[0, 4, 0x10, 0x6D]);
        c.push(DssType::Object, 2, &[1, 2, 3]);
        let b = c.bytes();
        // first: chained, different correlator
        assert_eq!(&b[..6], &[0, 10, 0xD0, 0x41, 0, 1]);
        // second: chained, same correlator as the next (the object)
        assert_eq!(&b[10..16], &[0, 10, 0xD0, 0x51, 0, 2]);
        // last: not chained
        assert_eq!(&b[20..26], &[0, 9, 0xD0, 0x03, 0, 2]);
        assert_eq!(b.len(), 29);
    }

    struct Slice<'a>(&'a [u8]);
    impl ByteSource for Slice<'_> {
        fn read_into(&mut self, n: usize, out: &mut Vec<u8>) -> Result<()> {
            if self.0.len() < n {
                return Err(crate::error::Error::Closed);
            }
            out.extend_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(())
        }
        fn read_array<const N: usize>(&mut self) -> Result<[u8; N]> {
            let mut v = Vec::new();
            self.read_into(N, &mut v)?;
            Ok(v.try_into().unwrap())
        }
    }

    fn unlimited() -> usize {
        usize::MAX
    }

    #[test]
    fn segments_are_joined_on_read() {
        let payload: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let mut c = RequestChain::new();
        c.push(DssType::Object, 9, &payload);
        c.push(DssType::Request, 10, &[0, 4, 1, 2]);
        let mut src = Slice(c.bytes());
        let a = read_dss(&mut src, &mut unlimited()).unwrap();
        assert_eq!((a.ty, a.chained, a.same_correlator, a.correlator), (3, true, false, 9));
        assert_eq!(a.payload, payload);
        let b = read_dss(&mut src, &mut unlimited()).unwrap();
        assert_eq!((b.ty, b.chained, b.correlator, b.payload), (1, false, 10, vec![0, 4, 1, 2]));
        assert!(src.0.is_empty());
    }

    #[test]
    fn a_reply_that_streams_on_is_cut_off() {
        // empty continuation segments (2 bytes each) add no payload: they still use up the budget
        let mut bytes = vec![0xFF, 0xFF, 0xD0, 0x03, 0, 1];
        bytes.extend(vec![0u8; 32761]);
        for _ in 0..100 {
            bytes.extend_from_slice(&[0x80, 0x02]);
        }
        bytes.extend_from_slice(&[0, 2]);
        assert!(read_dss(&mut Slice(&bytes), &mut 32_900).is_err());
        assert!(read_dss(&mut Slice(&bytes), &mut 33_000).is_ok());
        // the budget carries over to the next DSS of the chain
        let mut two = Vec::new();
        for _ in 0..2 {
            two.extend_from_slice(&[0, 10, 0xD0, 0x03, 0, 1, 1, 2, 3, 4]);
        }
        let mut budget = 15;
        let mut src = Slice(&two);
        assert!(read_dss(&mut src, &mut budget).is_ok());
        assert!(read_dss(&mut src, &mut budget).is_err());
    }

    #[test]
    fn bad_identifier_is_a_protocol_error() {
        let mut src = Slice(&[0, 6, 0xC0, 1, 0, 1]);
        assert!(read_dss(&mut src, &mut unlimited()).is_err());
    }

    #[test]
    fn long_payload_is_segmented() {
        let payload = vec![7u8; 70_000];
        let mut c = RequestChain::new();
        c.push(DssType::Object, 9, &payload);
        let b = c.bytes();
        // first segment: 32767 bytes with the continuation bit, header kept
        assert_eq!(&b[..6], &[0xFF, 0xFF, 0xD0, 0x03, 0, 9]);
        let second = 32767;
        assert_eq!(&b[second..second + 2], &[0xFF, 0xFF]);
        let third = second + 32767;
        let last = (70_000 - 32761 - 32765 + 2) as u16;
        assert_eq!(&b[third..third + 2], &last.to_be_bytes());
        assert_eq!(b.len(), 70_000 + 6 + 2 + 2);
    }
}
