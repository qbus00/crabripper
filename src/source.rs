//! Buffered reader over a response body (already-read header leftovers, the
//! socket, de-chunked if needed).

use crate::http::Body;
use std::io::{self, Read};

/// How much to read at once. A read returns what has arrived, so a large buffer
/// adds no delay: it only saves reads when a lot is waiting.
const SIZE: usize = 256 * 1024;

pub struct Source {
    body: Body,
    buf: Vec<u8>,
    // The unread bytes are buf[pos..end].
    pos: usize,
    end: usize,
}

impl Source {
    pub fn new(body: Body) -> Self {
        Source {
            body,
            buf: vec![0; SIZE],
            pos: 0,
            end: 0,
        }
    }

    /// How many bytes can be had without waiting for the network.
    pub fn buffered(&self) -> usize {
        self.end - self.pos
    }

    /// One read from the network. Returns false on EOF.
    fn more(&mut self) -> io::Result<bool> {
        // Move what is left, less than a block, to the front.
        self.buf.copy_within(self.pos..self.end, 0);
        self.end -= self.pos;
        self.pos = 0;
        if self.end == self.buf.len() {
            // A block larger than the buffer. Its size can come from the server
            // (icy-metaint, validated upstream): only grow for what arrives.
            self.buf.resize(2 * self.end, 0);
        }
        let n = self.body.read(&mut self.buf[self.end..])?;
        self.end += n;
        Ok(n > 0)
    }

    /// Read until `n` bytes are buffered. Returns false if EOF hit first.
    fn gather(&mut self, n: usize) -> io::Result<bool> {
        while self.buffered() < n {
            if !self.more()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn take(&mut self, n: usize) -> &[u8] {
        let start = self.pos;
        self.pos += n.min(self.buffered());
        &self.buf[start..self.pos]
    }

    /// Look at up to `n` upcoming bytes without consuming them (fewer at EOF).
    pub fn peek(&mut self, n: usize) -> io::Result<&[u8]> {
        self.gather(n)?;
        Ok(&self.buf[self.pos..self.end.min(self.pos + n)])
    }

    /// The next `n` bytes. If the stream ends (false) or fails first, whatever
    /// did arrive comes with that result.
    pub fn block(&mut self, n: usize) -> (&[u8], io::Result<bool>) {
        let full = self.gather(n);
        (self.take(n), full)
    }

    /// The next bytes, at most `max`, waiting only if there are none. Returns
    /// false on EOF.
    pub fn some(&mut self, max: usize) -> (&[u8], io::Result<bool>) {
        let any = self.gather(1);
        (self.take(max), any)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stream that arrives in the given pieces, then fails.
    struct Pieces(Vec<Vec<u8>>);

    impl Read for Pieces {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            let n = self.0[0].len().min(buf.len());
            buf[..n].copy_from_slice(&self.0[0][..n]);
            self.0[0].drain(..n);
            if self.0[0].is_empty() {
                self.0.remove(0);
            }
            Ok(n)
        }
    }

    #[test]
    fn blocks_across_reads_and_what_came_before_an_error() {
        let all: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        let pieces = [&all[..5], &all[5..300_000], &all[300_000..]];
        let mut s = Source::new(Box::new(Pieces(pieces.map(<[u8]>::to_vec).to_vec())));
        assert_eq!(s.peek(3).unwrap(), &all[..3]);
        let mut got = Vec::new();
        for n in [3, 1, 4000, 600_000] {
            let (b, full) = s.block(n); // the last one is larger than the buffer
            assert!(full.unwrap() && b.len() == n);
            got.extend_from_slice(b);
        }
        let (b, any) = s.some(10);
        assert!(any.unwrap() && b.len() == 10);
        got.extend_from_slice(b);
        let (b, full) = s.block(1_000_000);
        assert!(full.is_err());
        got.extend_from_slice(b);
        assert!(got == all);
    }

    #[test]
    fn end_of_stream() {
        let mut s = Source::new(Box::new(io::Cursor::new(b"abc".to_vec())));
        assert_eq!(s.peek(64).unwrap(), b"abc");
        assert!(matches!(s.block(4), (b"abc", Ok(false))));
        assert!(matches!(s.some(9), (b"", Ok(false))));
    }
}
