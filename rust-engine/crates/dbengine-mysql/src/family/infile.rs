//! `LOAD DATA LOCAL INFILE`: refused, with the connection kept.
//!
//! A server that allows `LOCAL INFILE` (MariaDB does by default) answers `LOAD DATA LOCAL INFILE '<file>' ...` by asking the client for
//! the file. The driver sends no file from this computer on a statement's say-so, and `mysql_async` with no handler gives up on the
//! request without telling the server, so the exchange is left half done and the connection is lost. This handler answers the request
//! with a stream that ends in an error: `mysql_async` then closes the exchange properly (an empty file for the server, which loads
//! nothing) and returns the error, and the session stays usable.

use bytes::Bytes;
use futures_core::future::BoxFuture;
use futures_core::Stream;
use mysql_async::prelude::GlobalHandler;
use mysql_async::InfileData;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

pub(super) struct RefuseLocalInfile;

impl GlobalHandler for RefuseLocalInfile {
    fn handle(&self, _file_name: &[u8]) -> BoxFuture<'static, Result<InfileData, mysql_async::LocalInfileError>> {
        Box::pin(async { Ok(Box::pin(Refusal(false)) as InfileData) })
    }
}

/// A stream with one item, the refusal.
struct Refusal(bool);

impl Stream for Refusal {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.0 {
            return Poll::Ready(None);
        }
        self.0 = true;
        Poll::Ready(Some(Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "LOAD DATA LOCAL INFILE is not supported: tablex does not send files from this computer",
        ))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stream_is_one_refusal_and_then_its_end() {
        let waker = std::task::Waker::noop();
        let mut context = Context::from_waker(waker);
        let mut stream = Box::pin(Refusal(false));
        match stream.as_mut().poll_next(&mut context) {
            Poll::Ready(Some(Err(error))) => assert_eq!(error.kind(), io::ErrorKind::PermissionDenied),
            other => panic!("{other:?}"),
        }
        assert!(matches!(stream.as_mut().poll_next(&mut context), Poll::Ready(None)));
    }
}
