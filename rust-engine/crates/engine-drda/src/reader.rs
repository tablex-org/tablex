//! A cursor over received bytes with the byte order the server announced (TYPDEFNAM).
//!
//! `Short` means "the buffer ends inside this item": while decoding a row it is not a protocol error,
//! the rest of the row arrives with the next query block.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Short;

pub(crate) type Take<T> = std::result::Result<T, Short>;

#[derive(Clone)]
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pub(crate) pos: usize,
    /// Byte order of the integer and floating point types (QTDSQLX86 is little-endian,
    /// QTDSQLASC and the mainframe definitions are big-endian).
    pub(crate) le: bool,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8], le: bool) -> Self {
        Reader { buf, pos: 0, le }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }

    pub(crate) fn bytes(&mut self, n: usize) -> Take<&'a [u8]> {
        if self.remaining() < n {
            return Err(Short);
        }
        let out = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(out)
    }

    pub(crate) fn skip(&mut self, n: usize) -> Take<()> {
        self.bytes(n).map(|_| ())
    }

    pub(crate) fn u8(&mut self) -> Take<u8> {
        Ok(self.bytes(1)?[0])
    }

    /// The 2-byte length prefix of the variable-length character and byte types: always big-endian.
    pub(crate) fn len16(&mut self) -> Take<usize> {
        let b = self.bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]) as usize)
    }

    pub(crate) fn i16(&mut self) -> Take<i16> {
        let b = self.bytes(2)?;
        let a = [b[0], b[1]];
        Ok(if self.le { i16::from_le_bytes(a) } else { i16::from_be_bytes(a) })
    }

    pub(crate) fn i32(&mut self) -> Take<i32> {
        let b = self.bytes(4)?;
        let a = [b[0], b[1], b[2], b[3]];
        Ok(if self.le { i32::from_le_bytes(a) } else { i32::from_be_bytes(a) })
    }

    pub(crate) fn i64(&mut self) -> Take<i64> {
        let b = self.bytes(8)?;
        let a: [u8; 8] = b.try_into().unwrap();
        Ok(if self.le { i64::from_le_bytes(a) } else { i64::from_be_bytes(a) })
    }
}
